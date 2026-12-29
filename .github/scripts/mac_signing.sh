#!/usr/bin/env bash
# loads the signing certs and the notary login into a throwaway keychain
set -euo pipefail

umask 077
keychain="${RUNNER_TEMP}/signing.keychain-db"
password=$(openssl rand -hex 24)
security create-keychain -p "${password}" "${keychain}"
security set-keychain-settings -lut 21600 "${keychain}"
security unlock-keychain -p "${password}" "${keychain}"
security list-keychains -d user -s "${keychain}"
security default-keychain -s "${keychain}"

for p12 in "${APP_P12}" "${INSTALLER_P12}"; do
  base64 -d <<< "${p12}" > "${RUNNER_TEMP}/cert.p12"
  security import "${RUNNER_TEMP}/cert.p12" -k "${keychain}" -P "${CERTS_PASSWORD}" -T /usr/bin/codesign -T /usr/bin/productsign
done
# without this codesign waits for a popup nobody can click
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "${password}" "${keychain}" > /dev/null
security find-identity -v "${keychain}"

echo "${NOTARY_KEY}" > "${RUNNER_TEMP}/notary.p8"
xcrun notarytool store-credentials tiles-notary-profile --keychain "${keychain}" \
  --key "${RUNNER_TEMP}/notary.p8" --key-id "${NOTARY_KEY_ID}" --issuer "${NOTARY_ISSUER_ID}"
rm "${RUNNER_TEMP}/cert.p12" "${RUNNER_TEMP}/notary.p8"
