-- all times are unix microseconds

CREATE TABLE customers (
    polar_customer_id TEXT PRIMARY KEY,
    benefit_granted INTEGER NOT NULL CHECK (benefit_granted IN (0, 1)),
    period_end INTEGER,
    cancel_at_period_end INTEGER CHECK (cancel_at_period_end IN (0, 1)),
    state_synced_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE license_keys (
    polar_license_key_id TEXT PRIMARY KEY,
    polar_customer_id TEXT NOT NULL REFERENCES customers (polar_customer_id),
    polar_benefit_id TEXT NOT NULL,
    key_hash BLOB NOT NULL UNIQUE CHECK (length(key_hash) = 32),
    display_key TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('granted', 'revoked', 'disabled')),
    limit_activations INTEGER NOT NULL CHECK (limit_activations > 0),
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_license_keys_customer ON license_keys (polar_customer_id);

CREATE TABLE activations (
    polar_activation_id TEXT PRIMARY KEY,
    device_did TEXT NOT NULL,
    polar_license_key_id TEXT NOT NULL REFERENCES license_keys (polar_license_key_id),
    polar_customer_id TEXT NOT NULL REFERENCES customers (polar_customer_id),
    device_label TEXT,
    active INTEGER NOT NULL CHECK (active IN (0, 1)),
    created_at INTEGER NOT NULL,
    last_refreshed_at INTEGER NOT NULL,
    last_polar_verified_at INTEGER NOT NULL,
    deactivated_at INTEGER,
    CHECK ((active = 1) = (deactivated_at IS NULL))
) STRICT;

CREATE UNIQUE INDEX idx_activations_active_device ON activations (device_did) WHERE active = 1;
CREATE INDEX idx_activations_license_key ON activations (polar_license_key_id);
CREATE INDEX idx_activations_customer ON activations (polar_customer_id);

CREATE TABLE webhook_events (
    webhook_id TEXT PRIMARY KEY,
    event_type TEXT NOT NULL,
    received_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE nonces (
    nonce TEXT PRIMARY KEY,
    device_did TEXT NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_nonces_expires_at ON nonces (expires_at);

CREATE TABLE activation_locks (
    device_did TEXT PRIMARY KEY,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
