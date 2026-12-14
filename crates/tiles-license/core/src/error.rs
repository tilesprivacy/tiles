use http::StatusCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidRequest,
    InvalidSignature,
    SignatureExpired,
    InvalidWebhookSignature,
    RelayUnauthorized,
    NonceReplayed,
    LicenseRevoked,
    DeviceNotActivated,
    NotFound,
    MethodNotAllowed,
    LengthRequired,
    PayloadTooLarge,
    RateLimited,
    InternalError,
    PolarUpstreamError,
    ActivationLimitReached,
    LicenseNotFound,
    ActivationNotFound,
    AlreadyActivated,
    ActivationInProgress,
    TokenMissing,
    InvalidToken,
    TokenExpired,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidSignature => "invalid_signature",
            Self::SignatureExpired => "signature_expired",
            Self::InvalidWebhookSignature => "invalid_webhook_signature",
            Self::RelayUnauthorized => "relay_unauthorized",
            Self::NonceReplayed => "nonce_replayed",
            Self::LicenseRevoked => "license_revoked",
            Self::DeviceNotActivated => "device_not_activated",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::LengthRequired => "length_required",
            Self::PayloadTooLarge => "payload_too_large",
            Self::RateLimited => "rate_limited",
            Self::InternalError => "internal_error",
            Self::PolarUpstreamError => "polar_upstream_error",
            Self::ActivationLimitReached => "activation_limit_reached",
            Self::LicenseNotFound => "license_not_found",
            Self::ActivationNotFound => "activation_not_found",
            Self::AlreadyActivated => "already_activated",
            Self::ActivationInProgress => "activation_in_progress",
            Self::TokenMissing => "token_missing",
            Self::InvalidToken => "invalid_token",
            Self::TokenExpired => "token_expired",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::InvalidSignature
            | Self::SignatureExpired
            | Self::InvalidWebhookSignature
            | Self::RelayUnauthorized
            | Self::NonceReplayed
            | Self::TokenMissing
            | Self::InvalidToken
            | Self::TokenExpired => StatusCode::UNAUTHORIZED,
            Self::LicenseRevoked | Self::ActivationLimitReached => StatusCode::FORBIDDEN,
            Self::DeviceNotActivated
            | Self::NotFound
            | Self::LicenseNotFound
            | Self::ActivationNotFound => StatusCode::NOT_FOUND,
            Self::AlreadyActivated | Self::ActivationInProgress => StatusCode::CONFLICT,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::LengthRequired => StatusCode::LENGTH_REQUIRED,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
            Self::PolarUpstreamError => StatusCode::BAD_GATEWAY,
        }
    }
}
