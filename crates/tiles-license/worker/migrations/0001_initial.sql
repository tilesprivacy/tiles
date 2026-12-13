-- all times are unix microseconds

-- polar customers, one row per paying account, cached from polar's customer state
CREATE TABLE customers (
    polar_customer_id TEXT PRIMARY KEY,
    -- polar says this customer currently holds the plus benefit
    benefit_granted INTEGER NOT NULL CHECK (benefit_granted IN (0, 1)),
    -- end of the current plus billing period, null when there is no plus subscription
    period_end INTEGER,
    -- subscription is cancelled and lapses at period_end
    cancel_at_period_end INTEGER CHECK (cancel_at_period_end IN (0, 1)),
    -- when polar produced the state we stored, older writes lose to newer ones
    state_synced_at INTEGER NOT NULL,
    -- when we last wrote the row
    updated_at INTEGER NOT NULL
) STRICT;

-- polar license keys issued with the plus benefit
CREATE TABLE license_keys (
    polar_license_key_id TEXT PRIMARY KEY,
    polar_customer_id TEXT NOT NULL REFERENCES customers (polar_customer_id),
    polar_benefit_id TEXT NOT NULL,
    -- sha256 of the key, we never store the key itself
    key_hash BLOB NOT NULL UNIQUE CHECK (length(key_hash) = 32),
    -- polar's masked key for showing to the user
    display_key TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('granted', 'revoked', 'disabled')),
    -- max devices polar allows on this key
    limit_activations INTEGER NOT NULL CHECK (limit_activations > 0),
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_license_keys_customer ON license_keys (polar_customer_id);

-- a device bound to a license key, mirrors a polar activation. rows are kept after deactivation
CREATE TABLE activations (
    polar_activation_id TEXT PRIMARY KEY,
    -- device identity, did:key of the device's signing key
    device_did TEXT NOT NULL,
    polar_license_key_id TEXT NOT NULL REFERENCES license_keys (polar_license_key_id),
    polar_customer_id TEXT NOT NULL REFERENCES customers (polar_customer_id),
    -- user facing device name sent at activation
    device_label TEXT,
    active INTEGER NOT NULL CHECK (active IN (0, 1)),
    created_at INTEGER NOT NULL,
    -- last time the device fetched a fresh token
    last_refreshed_at INTEGER NOT NULL,
    -- last time polar confirmed this activation, refresh asks polar again once this is 12h old
    last_polar_verified_at INTEGER NOT NULL,
    deactivated_at INTEGER,
    CHECK ((active = 1) = (deactivated_at IS NULL))
) STRICT;

-- a device has at most one active activation
CREATE UNIQUE INDEX idx_activations_active_device ON activations (device_did) WHERE active = 1;
CREATE INDEX idx_activations_license_key ON activations (polar_license_key_id);
CREATE INDEX idx_activations_customer ON activations (polar_customer_id);

-- polar webhook ids already processed, so redeliveries are skipped. purged after 7 days
CREATE TABLE webhook_events (
    webhook_id TEXT PRIMARY KEY,
    event_type TEXT NOT NULL,
    received_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- nonces from signed device requests, a reused nonce is a replay. purged once expired
CREATE TABLE nonces (
    nonce TEXT PRIMARY KEY,
    device_did TEXT NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_nonces_expires_at ON nonces (expires_at);

-- per device mutex so two activations of the same device can't race, held for 30s max
CREATE TABLE activation_locks (
    device_did TEXT PRIMARY KEY,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
