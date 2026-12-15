use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::{
    Activation, ActivationMeta, CustomerState, LicenseKey, LicenseKeySecret,
    LicenseKeyWithActivations,
};
use uuid::Uuid;
use worker::wasm_bindgen::JsValue;
use worker::{
    AbortSignal, Env, Error, Fetch, Headers, Method, Request, RequestInit, console_error, web_sys,
};

use crate::ApiError;

const API_VERSION: &str = "2026-10";
const TIMEOUT_MS: u32 = 5_000;
const USER_AGENT: &str = concat!("tiles-license-worker/", env!("CARGO_PKG_VERSION"));

pub(crate) enum PolarError {
    NotFound,
    NotPermitted,
    Upstream,
    Internal,
}

impl From<PolarError> for ApiError {
    fn from(err: PolarError) -> Self {
        match err {
            PolarError::Upstream => ApiError::new(
                ErrorCode::PolarUpstreamError,
                "polar is unreachable, try again later",
            ),
            // not_found and not_permitted land here only when a route forgot to handle them
            _ => ApiError::new(ErrorCode::InternalError, "internal error"),
        }
    }
}

#[derive(Serialize)]
struct KeyRequest<'a> {
    key: &'a str,
    organization_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<ActivationMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    benefit_id: Option<Uuid>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

pub(crate) struct Polar {
    base: String,
    token: String,
    organization_id: Uuid,
}

impl Polar {
    pub(crate) fn from_env(env: &Env) -> worker::Result<Self> {
        let organization_id = env.var("POLAR_ORGANIZATION_ID")?.to_string();
        Ok(Self {
            base: env
                .var("POLAR_API_URL")?
                .to_string()
                .trim_end_matches('/')
                .to_owned(),
            token: env.secret("POLAR_ACCESS_TOKEN")?.to_string(),
            organization_id: Uuid::parse_str(&organization_id)
                .map_err(|err| Error::RustError(format!("POLAR_ORGANIZATION_ID: {err}")))?,
        })
    }

    pub(crate) async fn activate(
        &self,
        key: &LicenseKeySecret,
        label: &str,
        did: &str,
    ) -> Result<Activation, PolarError> {
        let body = KeyRequest {
            label: Some(label),
            meta: Some(ActivationMeta {
                did: Some(did.to_owned()),
            }),
            ..self.key_request(key)
        };
        let text = self
            .call(Method::Post, "/v1/license-keys/activate", Some(&body), 200)
            .await?;
        decode("/v1/license-keys/activate", &text)
    }

    // polar answers 404 for unknown, revoked and wrong-benefit keys alike
    pub(crate) async fn validate(
        &self,
        key: &LicenseKeySecret,
        benefit_id: Uuid,
    ) -> Result<LicenseKey, PolarError> {
        let body = KeyRequest {
            benefit_id: Some(benefit_id),
            ..self.key_request(key)
        };
        let text = self
            .call(Method::Post, "/v1/license-keys/validate", Some(&body), 200)
            .await?;
        decode("/v1/license-keys/validate", &text)
    }

    pub(crate) async fn deactivate(
        &self,
        key: &LicenseKeySecret,
        activation_id: Uuid,
    ) -> Result<(), PolarError> {
        let body = KeyRequest {
            activation_id: Some(activation_id),
            ..self.key_request(key)
        };
        self.call(
            Method::Post,
            "/v1/license-keys/deactivate",
            Some(&body),
            204,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn license_key(
        &self,
        id: Uuid,
    ) -> Result<LicenseKeyWithActivations, PolarError> {
        let path = format!("/v1/license-keys/{id}");
        let text = self.call(Method::Get, &path, None, 200).await?;
        decode(&path, &text)
    }

    pub(crate) async fn activation(
        &self,
        license_key_id: Uuid,
        activation_id: Uuid,
    ) -> Result<Activation, PolarError> {
        let path = format!("/v1/license-keys/{license_key_id}/activations/{activation_id}");
        let text = self.call(Method::Get, &path, None, 200).await?;
        decode(&path, &text)
    }

    pub(crate) async fn customer_state(
        &self,
        customer_id: Uuid,
    ) -> Result<CustomerState, PolarError> {
        let path = format!("/v1/customers/{customer_id}/state");
        let text = self.call(Method::Get, &path, None, 200).await?;
        decode(&path, &text)
    }

    fn key_request<'a>(&self, key: &'a LicenseKeySecret) -> KeyRequest<'a> {
        KeyRequest {
            key: key.as_str(),
            organization_id: self.organization_id,
            label: None,
            meta: None,
            activation_id: None,
            benefit_id: None,
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&KeyRequest<'_>>,
        want: u16,
    ) -> Result<String, PolarError> {
        let verb = method.as_ref().to_owned();
        let request = self.request(method, path, body).map_err(|err| {
            console_error!("polar {verb} {path}: building request failed: {err}");
            PolarError::Internal
        })?;
        let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(TIMEOUT_MS));
        let (status, text) = match send(request, &signal).await {
            Ok(reply) => reply,
            Err(err) => {
                console_error!("polar {verb} {path} failed: {err}");
                return Err(PolarError::Upstream);
            }
        };
        if status == want {
            return Ok(text);
        }
        let err = match status {
            404 => PolarError::NotFound,
            // a token missing a scope also gets 403, but with a different error name
            403 if serde_json::from_str::<ErrorBody>(&text)
                .is_ok_and(|body| body.error == "NotPermitted") =>
            {
                PolarError::NotPermitted
            }
            429 | 500..=599 => PolarError::Upstream,
            _ => PolarError::Internal,
        };
        if matches!(err, PolarError::Upstream | PolarError::Internal) {
            console_error!("polar {verb} {path} -> {status}");
        }
        Err(err)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&KeyRequest<'_>>,
    ) -> worker::Result<Request> {
        let headers = Headers::new();
        headers.set("authorization", &format!("Bearer {}", self.token))?;
        headers.set("accept", "application/json")?;
        headers.set("polar-version", API_VERSION)?;
        headers.set("user-agent", USER_AGENT)?;
        let mut init = RequestInit::new();
        init.with_method(method);
        if let Some(body) = body {
            headers.set("content-type", "application/json")?;
            init.with_body(Some(JsValue::from_str(&serde_json::to_string(body)?)));
        }
        init.with_headers(headers);
        Request::new_with_init(&format!("{}{path}", self.base), &init)
    }
}

async fn send(request: Request, signal: &AbortSignal) -> worker::Result<(u16, String)> {
    let mut response = Fetch::Request(request).send_with_signal(signal).await?;
    let status = response.status_code();
    Ok((status, response.text().await?))
}

// serde messages can quote input, and these bodies carry raw keys, so log only where it broke
fn decode<T: DeserializeOwned>(path: &str, text: &str) -> Result<T, PolarError> {
    serde_json::from_str(text).map_err(|err| {
        console_error!(
            "polar {path}: undecodable body, {:?} at {}:{}",
            err.classify(),
            err.line(),
            err.column()
        );
        PolarError::Internal
    })
}
