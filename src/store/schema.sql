-- Version 16, the schema of bentod 0.9, which can still open this database.
-- Times are RFC 3339 UTC text, memory is MiB, disk is GiB, and a checksum is
-- bare hex.

CREATE TABLE users (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL UNIQUE,
    email        TEXT NOT NULL,
    oidc_subject TEXT UNIQUE,
    subnet       TEXT NOT NULL UNIQUE, -- the /24 of the user
    created_at   TEXT NOT NULL
);

CREATE TABLE ssh_keys (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    public_key  TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    comment     TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_ssh_keys_fingerprint ON ssh_keys(fingerprint);

-- A link an unknown SSH key was offered. Only the token's hash is stored.
CREATE TABLE pairings (
    id             INTEGER PRIMARY KEY,
    token_hash     TEXT NOT NULL UNIQUE,
    public_key     TEXT NOT NULL,
    fingerprint    TEXT NOT NULL,
    comment        TEXT NOT NULL DEFAULT '',
    created_at     TEXT NOT NULL,
    expires_at     TEXT NOT NULL,
    linked_user_id INTEGER REFERENCES users(id) ON DELETE CASCADE
);

-- A machine is its /etc/machine-id. The name is a label. A runner has no
-- machine_id until its first answer.
CREATE TABLE hosts (
    id          INTEGER PRIMARY KEY,
    machine_id  TEXT,
    name        TEXT NOT NULL UNIQUE,
    libvirt_uri TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    endpoint    TEXT,
    enabled     INTEGER NOT NULL DEFAULT 1,
    placement   TEXT NOT NULL DEFAULT 'active'
                CHECK (placement IN ('active', 'draining', 'removed')),
    underlay    TEXT
);
CREATE UNIQUE INDEX idx_hosts_machine_id ON hosts(machine_id) WHERE machine_id IS NOT NULL;

-- What a machine last reported.
CREATE TABLE host_observations (
    host_id               INTEGER PRIMARY KEY REFERENCES hosts(id) ON DELETE CASCADE,
    health                TEXT NOT NULL DEFAULT 'unknown'
                          CHECK (health IN ('unknown', 'ok', 'unreachable', 'mismatched')),
    last_contact_at       TEXT,
    accepted_epoch        INTEGER NOT NULL DEFAULT 0,
    arch                  TEXT,
    cpu_count             INTEGER,
    memory_total_mib      INTEGER,
    storage_total_gib     INTEGER,
    storage_available_gib INTEGER,
    hypervisor_version    TEXT,
    last_error            TEXT,
    network_error         TEXT,
    network_checked_at    TEXT
);

-- How each user /24 divides into slots: /24 is one slot, /27 is eight.
CREATE TABLE deployment (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    runner_prefix INTEGER NOT NULL DEFAULT 24 CHECK (runner_prefix BETWEEN 24 AND 27)
);
INSERT INTO deployment (id) VALUES (1);

-- The machine that owns a slot owns it in every user's /24.
CREATE TABLE runner_slots (
    slot                INTEGER PRIMARY KEY,
    state               TEXT NOT NULL DEFAULT 'active'
                        CHECK (state IN ('active', 'draining', 'moving')),
    owner_host_id       INTEGER NOT NULL REFERENCES hosts(id),
    ownership_epoch     INTEGER NOT NULL DEFAULT 0,
    source_host_id      INTEGER REFERENCES hosts(id),
    destination_host_id INTEGER REFERENCES hosts(id),
    operation_id        TEXT
);

-- The one controller. Machines refuse an epoch lower than one they accepted.
CREATE TABLE controller_lease (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    holder_id  TEXT,
    epoch      INTEGER NOT NULL DEFAULT 0,
    expires_at TEXT
);
INSERT INTO controller_lease (id) VALUES (1);

-- An image with no source is retired: it backs old VMs and no new ones.
CREATE TABLE images (name TEXT PRIMARY KEY);
CREATE TABLE image_sources (
    image_name      TEXT NOT NULL REFERENCES images(name) ON DELETE CASCADE,
    arch            TEXT NOT NULL CHECK (arch IN ('x86_64', 'aarch64')),
    url             TEXT NOT NULL,
    pinned_checksum TEXT,
    PRIMARY KEY (image_name, arch)
);
CREATE TABLE image_versions (
    checksum     TEXT PRIMARY KEY,
    image_name   TEXT NOT NULL REFERENCES images(name),
    arch         TEXT NOT NULL CHECK (arch IN ('x86_64', 'aarch64')),
    size         INTEGER NOT NULL,
    virtual_size INTEGER,
    fetched_at   TEXT NOT NULL
);
-- Which versions a machine holds, and which one new VMs there use.
CREATE TABLE host_images (
    host_id     INTEGER NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    image_name  TEXT NOT NULL,
    checksum    TEXT NOT NULL REFERENCES image_versions(checksum),
    verified_at TEXT NOT NULL,
    current     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (host_id, checksum)
);
CREATE UNIQUE INDEX idx_host_images_current ON host_images(host_id, image_name) WHERE current = 1;

CREATE TABLE instances (
    uuid          TEXT PRIMARY KEY, -- also the libvirt domain UUID
    name          TEXT NOT NULL,
    owner_id      INTEGER NOT NULL REFERENCES users(id),
    host_id       INTEGER NOT NULL REFERENCES hosts(id),
    image_name    TEXT NOT NULL REFERENCES images(name),
    base_checksum TEXT NOT NULL REFERENCES image_versions(checksum),
    state         TEXT NOT NULL DEFAULT 'stopped'
                  CHECK (state IN ('running', 'stopped', 'starting', 'provisioning')),
    desired_state TEXT NOT NULL DEFAULT 'running' CHECK (desired_state IN ('running', 'stopped')),
    address       TEXT NOT NULL UNIQUE,
    mac           TEXT NOT NULL UNIQUE,
    vcpu          INTEGER NOT NULL,
    memory        INTEGER NOT NULL,
    disk          INTEGER NOT NULL,
    nested        INTEGER NOT NULL DEFAULT 0,
    ksm           INTEGER NOT NULL DEFAULT 1,
    http_port     INTEGER NOT NULL DEFAULT 80, -- 0 also means 80
    visibility    TEXT NOT NULL DEFAULT 'off' CHECK (visibility IN ('off', 'private', 'public')),
    created_at    TEXT NOT NULL,
    last_seen_at  TEXT,
    slot          INTEGER REFERENCES runner_slots(slot),
    arch          TEXT NOT NULL DEFAULT 'x86_64' CHECK (arch IN ('x86_64', 'aarch64')),
    hardware      TEXT NOT NULL DEFAULT 'current' CHECK (hardware IN ('current', 'restart-pending'))
);
CREATE UNIQUE INDEX idx_instances_name ON instances(name);
CREATE INDEX idx_instances_owner ON instances(owner_id);
CREATE TRIGGER instances_slot_owner_insert BEFORE INSERT ON instances
FOR EACH ROW WHEN NEW.slot IS NOT NULL BEGIN
    SELECT RAISE(ABORT, 'instance host does not own its slot') WHERE NOT EXISTS
        (SELECT 1 FROM runner_slots WHERE slot = NEW.slot AND owner_host_id = NEW.host_id);
END;
CREATE TRIGGER instances_slot_owner_update BEFORE UPDATE ON instances
FOR EACH ROW WHEN NEW.slot IS NOT NULL BEGIN
    SELECT RAISE(ABORT, 'instance host does not own its slot') WHERE NOT EXISTS
        (SELECT 1 FROM runner_slots WHERE slot = NEW.slot AND owner_host_id = NEW.host_id);
END;

CREATE TABLE shares (
    instance_uuid TEXT NOT NULL REFERENCES instances(uuid) ON DELETE CASCADE,
    user_id       INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at    TEXT NOT NULL,
    level         TEXT NOT NULL DEFAULT 'connect' CHECK (level IN ('visit', 'connect', 'manage')),
    PRIMARY KEY (instance_uuid, user_id)
);
CREATE TABLE everyone_shares (
    instance_uuid TEXT PRIMARY KEY REFERENCES instances(uuid) ON DELETE CASCADE,
    level         TEXT NOT NULL CHECK (level IN ('visit', 'connect', 'manage')),
    created_at    TEXT NOT NULL
);

-- A released name stays with its last owner for a while.
CREATE TABLE released_names (
    name              TEXT PRIMARY KEY,
    previous_owner_id INTEGER NOT NULL REFERENCES users(id),
    released_at       TEXT NOT NULL
);

-- What the MCP connector's OAuth server keeps. Secrets are keyed by hash.
CREATE TABLE oauth_records (
    kind       TEXT NOT NULL,
    key        TEXT NOT NULL,
    body       TEXT NOT NULL,
    client     TEXT,
    family     TEXT,
    subject    TEXT,
    alt        TEXT,
    expires_at INTEGER, -- nanoseconds since 1970, NULL for no expiry
    PRIMARY KEY (kind, key)
) WITHOUT ROWID;
CREATE INDEX oauth_records_client ON oauth_records (client);
CREATE INDEX oauth_records_family ON oauth_records (family);
CREATE INDEX oauth_records_subject ON oauth_records (subject);
CREATE UNIQUE INDEX oauth_records_alt ON oauth_records (kind, alt) WHERE alt IS NOT NULL;

-- Only version 0.9 reads these two.
CREATE TABLE tokens (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hash       TEXT NOT NULL UNIQUE,
    expires_at TEXT
);
CREATE TABLE dispatch_generations (object_id TEXT PRIMARY KEY, generation INTEGER NOT NULL);

CREATE TABLE schema_migrations (
    version    INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    applied_at TEXT NOT NULL
);
INSERT INTO schema_migrations VALUES (16, 'oauth_records', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));
