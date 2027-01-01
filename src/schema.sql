PRAGMA journal_mode=WAL;
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS drafts (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id)=52 AND id NOT GLOB '*[^a-z2-7]*'),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    body TEXT NOT NULL CHECK (json_valid(body)),
    updated REAL NOT NULL DEFAULT (unixepoch('subsec'))
) STRICT;
-- Drafts with no owner belong to the local-only workspace.
CREATE TABLE IF NOT EXISTS project_owners (
    project TEXT PRIMARY KEY REFERENCES drafts(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS project_owners_by_user ON project_owners(user_id, project);

-- A host address comes from an operator or their policy. A service name alone
-- cannot transfer approval to a different guest port or protocol.
CREATE TABLE IF NOT EXISTS port_requests (
    id INTEGER PRIMARY KEY,
    project TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
    service TEXT NOT NULL,
    protocol TEXT NOT NULL CHECK(protocol IN ('tcp','udp')),
    port INTEGER NOT NULL CHECK(port BETWEEN 1024 AND 65535 AND port NOT IN (8080,40587)),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 500),
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','denied','revoked')),
    listen TEXT,
    CHECK((status='approved') = (listen IS NOT NULL)),
    UNIQUE(project,service,protocol,port),
    UNIQUE(protocol,listen)
) STRICT;

-- A null address selects manual review. Only newly saved requests enter
-- the queue, including requests submitted by a separate stdio MCP process.
CREATE TABLE IF NOT EXISTS port_policy (
    id INTEGER PRIMARY KEY CHECK(id=1),
    revision INTEGER NOT NULL DEFAULT 0,
    address TEXT
) STRICT;
INSERT OR IGNORE INTO port_policy(id) VALUES (1);
CREATE TABLE IF NOT EXISTS port_auto (
    request INTEGER PRIMARY KEY REFERENCES port_requests(id) ON DELETE CASCADE,
    outcome TEXT NOT NULL CHECK(outcome IN ('queued','accepted','blocked'))
) STRICT;
CREATE INDEX IF NOT EXISTS queued_ports ON port_auto(request) WHERE outcome='queued';

-- A connection belongs to a person. Only an explicit grant lets a project use it.
CREATE TABLE IF NOT EXISTS connections (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    host TEXT NOT NULL,
    nonce BLOB NOT NULL CHECK (length(nonce) = 24),
    ciphertext BLOB NOT NULL,
    UNIQUE (user_id, name)
) STRICT;
CREATE TABLE IF NOT EXISTS connection_grants (
    project TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
    connection TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    PRIMARY KEY (project, connection)
) STRICT;
CREATE INDEX IF NOT EXISTS grants_by_connection ON connection_grants(connection, project);

CREATE TABLE IF NOT EXISTS apps (
    project TEXT PRIMARY KEY REFERENCES drafts(id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (json_valid(state))
) STRICT;

-- A draft revision guards every write, including chats and changes to the brief.
-- Only an accepted change of Git commit creates a source version. The VM's
-- repository holds the trees, blobs and refs for these commits.
CREATE TABLE IF NOT EXISTS app_versions (
    project TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
    version INTEGER NOT NULL CHECK (version > 0),
    revision INTEGER NOT NULL CHECK (revision > 0),
    created REAL NOT NULL DEFAULT (unixepoch('subsec')),
    commit_id TEXT NOT NULL CHECK (length(commit_id) = 40 AND commit_id NOT GLOB '*[^0-9a-f]*'),
    summary TEXT NOT NULL,
    services TEXT NOT NULL CHECK (json_type(services) = 'object'),
    PRIMARY KEY (project, version)
) STRICT;

-- The serving VM keeps its address and data while the owner edits the draft,
-- publishes a new version, or takes the app offline.
CREATE TABLE IF NOT EXISTS publications (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id)=52 AND id NOT GLOB '*[^a-z2-7]*'),
    project TEXT NOT NULL UNIQUE REFERENCES project_owners(project) ON DELETE CASCADE,
    title TEXT NOT NULL,
    version INTEGER NOT NULL,
    published_at REAL NOT NULL DEFAULT (unixepoch('subsec')),
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
    network INTEGER NOT NULL CHECK (network IN (0,1)),
    -- Published commits have their own IDs because they exclude draft history.
    release_commit TEXT NOT NULL CHECK (length(release_commit) = 40 AND release_commit NOT GLOB '*[^0-9a-f]*'),
    FOREIGN KEY (project, version) REFERENCES app_versions(project, version) ON DELETE CASCADE
) STRICT;

-- A successful deployment keeps a compact record even after its diagnostics
-- expire. The serving VM holds the Git objects, app_versions the declarations.
CREATE TABLE IF NOT EXISTS releases (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL REFERENCES publications(project) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    release_commit TEXT NOT NULL CHECK (length(release_commit) = 40 AND release_commit NOT GLOB '*[^0-9a-f]*'),
    network INTEGER NOT NULL CHECK (network IN (0,1)),
    published_at REAL NOT NULL,
    FOREIGN KEY (project, version) REFERENCES app_versions(project, version) ON DELETE CASCADE
) STRICT;
CREATE INDEX IF NOT EXISTS releases_by_project ON releases(project);

-- Attempts belong to the draft. A test may use an unsaved tree and has
-- no publication. Start and reserve the single active slot atomically.
CREATE TABLE IF NOT EXISTS deployments (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision > 0),
    version INTEGER NOT NULL CHECK (version >= 0),
    source_commit TEXT NOT NULL,
    target TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('publish','test','rollback')),
    started_at REAL NOT NULL DEFAULT (unixepoch('subsec')),
    finished_at REAL,
    status TEXT NOT NULL DEFAULT 'running' CHECK (status IN ('running','succeeded','failed','interrupted')),
    availability TEXT NOT NULL CHECK (availability IN
        ('unchanged','unpublished','updating','restored','unavailable','unknown','live')),
    error TEXT,
    release_commit TEXT,
    CHECK ((status='running') = (finished_at IS NULL))
) STRICT;
CREATE INDEX IF NOT EXISTS deployments_by_project ON deployments(project);
CREATE UNIQUE INDEX IF NOT EXISTS one_running_deployment ON deployments(project) WHERE status='running';

CREATE TABLE IF NOT EXISTS deployment_stages (
    deployment TEXT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
    stage TEXT NOT NULL,
    started_at REAL NOT NULL DEFAULT (unixepoch('subsec')),
    finished_at REAL,
    status TEXT NOT NULL CHECK (status IN ('running','succeeded','failed','interrupted')),
    reason TEXT,
    exit_code INTEGER,
    output TEXT CHECK (octet_length(output) <= 65536),
    truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0,1)),
    CHECK ((status='running') = (finished_at IS NULL)),
    PRIMARY KEY (deployment,stage)
) STRICT;
CREATE INDEX IF NOT EXISTS stage_output_expiry ON deployment_stages(started_at) WHERE output IS NOT NULL;

-- Private and published apps share a VM namespace. Reserve the serving VM's
-- ID for its lifetime, including while the app is offline.
CREATE TRIGGER IF NOT EXISTS reserve_publication_id BEFORE INSERT ON drafts
WHEN EXISTS (SELECT 1 FROM publications WHERE id = NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'App address already in use');
END;

-- Drafts use the latest accepted version. A publication pins the version
-- installed on its serving VM until a new release transaction commits.
CREATE VIEW IF NOT EXISTS network_machines AS
SELECT d.id AS vm, d.id AS project, coalesce(o.user_id, 'local') AS owner,
       0 AS published, d.body ->> '$.title' AS title, 1 AS active,
       coalesce(v.services,'{}') AS services
FROM drafts d
LEFT JOIN project_owners o ON o.project=d.id
LEFT JOIN app_versions v ON v.project=d.id AND v.version=(
    SELECT max(version) FROM app_versions WHERE project=d.id)
UNION ALL
SELECT p.id, p.project, o.user_id, 1, p.title, p.active, v.services
FROM publications p
JOIN project_owners o ON o.project=p.project
JOIN app_versions v ON v.project=p.project AND v.version=p.version;

CREATE TABLE IF NOT EXISTS app_turns (
    project TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision > 0),
    created REAL NOT NULL DEFAULT (unixepoch('subsec')),
    before_version INTEGER NOT NULL CHECK (before_version >= 0),
    after_version INTEGER NOT NULL CHECK (after_version >= before_version),
    before_commit TEXT,
    after_commit TEXT,
    summary TEXT NOT NULL,
    activity TEXT NOT NULL CHECK (json_type(activity)='array'),
    brief TEXT NOT NULL CHECK (json_type(brief)='object'),
    PRIMARY KEY (project, revision)
) STRICT;

-- A single chat turn can make many provider requests. A failed edit or
-- restored project must not erase usage already incurred by that person.
CREATE TABLE IF NOT EXISTS model_usage (
    id INTEGER PRIMARY KEY,
    user_id TEXT NOT NULL,
    project TEXT NOT NULL,
    model TEXT NOT NULL,
    started INTEGER NOT NULL DEFAULT (unixepoch()),
    response_id TEXT UNIQUE,
    input_tokens INTEGER,
    cached_tokens INTEGER,
    cache_write_tokens INTEGER,
    output_tokens INTEGER,
    reasoning_tokens INTEGER,
    estimated_usd REAL
) STRICT;
CREATE INDEX IF NOT EXISTS model_usage_by_user ON model_usage(user_id, project, started);

-- The operations sampler runs only on hosts with named administrators.
CREATE TABLE IF NOT EXISTS ops_samples (
    vm TEXT NOT NULL, step INTEGER NOT NULL, at INTEGER NOT NULL,
    cpu REAL NOT NULL, ticks INTEGER NOT NULL, memory INTEGER NOT NULL,
    disk INTEGER NOT NULL, samples INTEGER NOT NULL, last_active INTEGER,
    PRIMARY KEY(vm,step,at)
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS ops_expiry ON ops_samples(step,at);

CREATE TABLE IF NOT EXISTS ops_events (
    id INTEGER PRIMARY KEY, at INTEGER NOT NULL, vm TEXT, component TEXT NOT NULL,
    level TEXT NOT NULL, message TEXT NOT NULL, trace TEXT, actor TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS ops_by_vm ON ops_events(vm,at);
CREATE INDEX IF NOT EXISTS ops_by_time ON ops_events(at);

CREATE TABLE IF NOT EXISTS ops_wakes (
    boot TEXT PRIMARY KEY, vm TEXT NOT NULL, started INTEGER NOT NULL,
    reason TEXT NOT NULL, duration_ms INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS wakes_by_vm ON ops_wakes(vm,started);

CREATE TABLE IF NOT EXISTS ops_alerts (
    key TEXT PRIMARY KEY, vm TEXT, message TEXT NOT NULL,
    since INTEGER NOT NULL, resolved INTEGER
) STRICT;

PRAGMA user_version=2;
COMMIT;
