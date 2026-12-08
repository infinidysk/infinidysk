PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE goose_db_version (
		id INTEGER PRIMARY KEY AUTOINCREMENT,
		version_id INTEGER NOT NULL,
		is_applied INTEGER NOT NULL,
		tstamp TIMESTAMP DEFAULT (datetime('now'))
	);
INSERT INTO goose_db_version VALUES(1,0,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(2,1,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(3,2,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(4,3,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(5,4,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(6,5,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(7,6,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(8,7,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(9,8,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(10,9,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(11,10,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(12,11,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(13,12,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(14,13,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(15,14,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(16,15,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(17,16,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(18,17,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(19,18,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(20,19,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(21,20,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(22,21,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(23,22,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(24,23,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(25,24,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(26,25,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(27,26,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(28,27,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(29,28,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(30,29,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(31,30,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(32,31,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(33,32,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(34,33,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(35,34,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(36,35,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(37,36,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(38,37,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(39,38,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(40,39,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(41,40,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(42,41,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(43,42,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(44,43,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(45,44,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(46,45,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(47,46,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(48,47,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(49,48,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(50,49,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(51,50,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(52,51,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(53,52,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(54,53,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(55,54,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(56,55,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(57,56,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(58,57,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(59,58,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(60,59,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(61,60,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(62,61,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(63,62,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(64,63,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(65,64,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(66,65,1,'2026-12-08 03:08:03');
INSERT INTO goose_db_version VALUES(67,66,1,'2026-12-08 03:08:03');
CREATE TABLE queue_stats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    total_queued INTEGER NOT NULL DEFAULT 0,
    total_processing INTEGER NOT NULL DEFAULT 0,
    total_completed INTEGER NOT NULL DEFAULT 0,
    total_failed INTEGER NOT NULL DEFAULT 0,
    avg_processing_time_ms INTEGER DEFAULT NULL,
    last_updated DATETIME DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO queue_stats VALUES(1,0,0,0,0,NULL,'2026-12-08 03:08:03');
CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT UNIQUE NOT NULL,           -- Unique user identifier from auth provider
    email TEXT,                             -- User email address
    name TEXT,                              -- User display name (nullable after migration 005)
    avatar_url TEXT,                        -- User avatar image URL
    provider TEXT NOT NULL,                 -- OAuth provider (github, google, dev, direct, etc.)
    provider_id TEXT,                       -- Provider-specific user ID
    is_admin BOOLEAN DEFAULT FALSE,         -- Admin privileges flag
    password_hash TEXT,                     -- Password hash for direct authentication
    api_key TEXT,                           -- API key for programmatic access
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    last_login DATETIME,                    -- Track last login time
    
    -- Ensure unique provider/provider_id combination
    UNIQUE(provider, provider_id)
);
INSERT INTO users VALUES(1,'1',NULL,NULL,NULL,'direct',NULL,1,NULL,'fixture-api-key','2026-12-08 03:08:18','2026-12-08 03:08:18',NULL);
CREATE TABLE system_stats (
    key TEXT PRIMARY KEY,
    value BIGINT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO system_stats VALUES('bytes_downloaded',0,'2026-12-08 03:08:03');
INSERT INTO system_stats VALUES('articles_downloaded',0,'2026-12-08 03:08:03');
INSERT INTO system_stats VALUES('max_download_speed',0,'2026-12-08 03:08:03');
CREATE TABLE system_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO system_state VALUES('virtual_paths_normalized','1','2026-12-08 03:08:03');
CREATE TABLE import_daily_stats (
    day DATE PRIMARY KEY,
    completed_count INTEGER DEFAULT 0,
    failed_count INTEGER DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
, bytes_downloaded BIGINT DEFAULT 0);
CREATE TABLE import_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    nzb_id INTEGER, -- Link to the original queue item (if still exists)
    nzb_name TEXT NOT NULL,
    file_name TEXT NOT NULL,
    file_size BIGINT,
    virtual_path TEXT NOT NULL,
    category TEXT,
    completed_at DATETIME DEFAULT CURRENT_TIMESTAMP, download_id TEXT DEFAULT NULL, metadata TEXT, indexer TEXT DEFAULT NULL,
    
    -- Index for fast sorting of recent items
    FOREIGN KEY(nzb_id) REFERENCES import_queue(id) ON DELETE SET NULL
);
INSERT INTO import_history VALUES(1,1,'1.nzb','1.mkv',20380,'/tv/1/1.mkv','tv','2026-12-08 03:08:18','0190a6f2-0c3e-7d4b-8a1f-000000000001',NULL,NULL);
INSERT INTO import_history VALUES(2,1,'1.nzb','2.mkv',24496,'/tv/1/2.mkv','tv','2026-12-08 03:08:18','0190a6f2-0c3e-7d4b-8a1f-000000000001',NULL,NULL);
INSERT INTO import_history VALUES(3,NULL,'9.nzb','9.mkv',1,'/tv/9/9.mkv','tv','2026-12-08 03:08:18',NULL,NULL,NULL);
CREATE TABLE import_hourly_stats (
    hour DATETIME PRIMARY KEY, -- Start of the hour (e.g., 2026-02-20 14:00:00)
    completed_count INTEGER DEFAULT 0,
    failed_count INTEGER DEFAULT 0,
    bytes_downloaded INTEGER DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE provider_hourly_stats (
    hour DATETIME NOT NULL,
    provider_id TEXT NOT NULL,
    bytes_downloaded BIGINT DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (hour, provider_id)
);
CREATE TABLE IF NOT EXISTS "media_files" (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_name TEXT NOT NULL,
    instance_type TEXT NOT NULL CHECK(instance_type IN ('radarr', 'sonarr', 'lidarr', 'readarr', 'whisparr')),
    external_id INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    file_size INTEGER,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    file_id INTEGER
);
CREATE TABLE import_migrations (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    source         TEXT    NOT NULL,
    external_id    TEXT    NOT NULL,
    queue_item_id  INTEGER,
    relative_path  TEXT    NOT NULL DEFAULT '',
    final_path     TEXT,
    status         TEXT    NOT NULL DEFAULT 'pending',
    error          TEXT,
    created_at     TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at     TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(source, external_id)
);
CREATE TABLE provider_speed_tests_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    provider_id TEXT NOT NULL,
    speed_mbps REAL NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE indexer_import_stats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    indexer TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('success', 'failed')),
    error_message TEXT DEFAULT NULL,
    download_id TEXT DEFAULT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE nzb_store_refs (
    store_path TEXT NOT NULL PRIMARY KEY,
    ref_count  INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME NOT NULL DEFAULT (datetime('now'))
);
CREATE TABLE IF NOT EXISTS "file_health" (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_path TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending', 'checking', 'healthy', 'repair_triggered', 'corrupted', 'degraded')),
    last_checked DATETIME DEFAULT CURRENT_TIMESTAMP,
    last_error TEXT DEFAULT NULL,
    retry_count INTEGER NOT NULL DEFAULT 0,
    max_retries INTEGER NOT NULL DEFAULT 2,
    repair_retry_count INTEGER NOT NULL DEFAULT 0,
    max_repair_retries INTEGER NOT NULL DEFAULT 3,
    source_nzb_path TEXT DEFAULT NULL,
    error_details TEXT DEFAULT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    release_date DATETIME,
    scheduled_check_at DATETIME,
    library_path TEXT DEFAULT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    streaming_failure_count INTEGER DEFAULT 0,
    is_masked BOOLEAN DEFAULT FALSE,
    metadata JSONB DEFAULT NULL,
    indexer TEXT DEFAULT NULL
, download_id TEXT DEFAULT NULL);
INSERT INTO file_health VALUES(1,'tv/1/1.mkv','healthy','2026-12-08 03:08:18',NULL,0,2,0,3,NULL,NULL,'2026-12-08 03:08:18','2026-12-08 03:08:18',NULL,NULL,'/library/tv/1/1.mkv',0,0,0,NULL,NULL,NULL);
INSERT INTO file_health VALUES(2,'tv/3/13.mkv','corrupted','2026-12-08 03:08:18',NULL,0,2,0,3,NULL,NULL,'2026-12-08 03:08:18','2026-12-08 03:08:18',NULL,NULL,'/library/tv/3/13.mkv',0,0,0,NULL,NULL,NULL);
CREATE TABLE par2_repair_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_path TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    failing_segment_id TEXT,
    dead_segment_ids TEXT,
    next_attempt_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
, nzb_path TEXT DEFAULT NULL, started_at TIMESTAMP, finished_at TIMESTAMP, release_ref TEXT DEFAULT NULL, member_paths TEXT DEFAULT NULL);
CREATE TABLE IF NOT EXISTS "import_queue" (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    nzb_path TEXT NOT NULL,
    relative_path TEXT DEFAULT NULL,
    storage_path TEXT DEFAULT NULL,
    priority INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending', 'processing', 'completed', 'failed', 'fallback', 'waiting_repair')),
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    started_at DATETIME DEFAULT NULL,
    completed_at DATETIME DEFAULT NULL,
    retry_count INTEGER NOT NULL DEFAULT 0,
    max_retries INTEGER NOT NULL DEFAULT 3,
    error_message TEXT DEFAULT NULL,
    batch_id TEXT DEFAULT NULL,
    metadata TEXT DEFAULT NULL,
    category TEXT DEFAULT NULL,
    file_size BIGINT DEFAULT NULL,
    target_path TEXT,
    download_id TEXT DEFAULT NULL,
    skip_arr_notification BOOLEAN NOT NULL DEFAULT FALSE,
    skip_post_import_links BOOLEAN NOT NULL DEFAULT FALSE,
    indexer TEXT DEFAULT NULL, peer_hold INTEGER NOT NULL DEFAULT 0, peer_skip_fast_path INTEGER NOT NULL DEFAULT 0, content_identity TEXT DEFAULT NULL,
    UNIQUE(nzb_path)
);
INSERT INTO import_queue VALUES(1,'/config/.nzbs/tv/1.nzb',NULL,NULL,2,'completed','2026-12-08 03:08:18','2026-12-08 03:08:18',NULL,NULL,0,3,NULL,NULL,NULL,'tv',NULL,NULL,'0190a6f2-0c3e-7d4b-8a1f-000000000001',0,0,NULL,0,0,NULL);
INSERT INTO import_queue VALUES(2,'/config/.nzbs/tv/2.nzb',NULL,NULL,2,'failed','2026-12-08 03:08:18','2026-12-08 03:08:18',NULL,NULL,0,3,NULL,NULL,NULL,'tv',NULL,NULL,'0190a6f2-0c3e-7d4b-8a1f-000000000002',0,0,NULL,0,0,NULL);
INSERT INTO import_queue VALUES(3,'/config/.nzbs/tv/3.nzb',NULL,NULL,1,'pending','2026-12-08 03:08:18','2026-12-08 03:08:18',NULL,NULL,0,3,NULL,NULL,NULL,'tv',NULL,NULL,'0190a6f2-0c3e-7d4b-8a1f-000000000003',0,0,NULL,0,0,NULL);
CREATE TABLE rss_import_receipts (
    entry_id TEXT PRIMARY KEY,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE duplicate_lookup_catalog (
    file_path TEXT PRIMARY KEY,
    original_name TEXT NOT NULL,
    file_size BIGINT NOT NULL,
    identity TEXT NOT NULL,
    fingerprint TEXT NOT NULL DEFAULT ''
);
CREATE TABLE peernet_content_index (
    file_path TEXT PRIMARY KEY,
    file_id TEXT NOT NULL,
    release_id TEXT NOT NULL DEFAULT '',
    indexed_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
, release_scheme INTEGER NOT NULL DEFAULT 0, group_key TEXT NOT NULL DEFAULT '');
CREATE TABLE peernet_networks (
    network_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL CHECK (role IN ('host', 'member', 'open')),
    exposure_level INTEGER NOT NULL DEFAULT 0 CHECK (exposure_level BETWEEN 0 AND 3),
    allow_private_addresses INTEGER NOT NULL DEFAULT 0 CHECK (allow_private_addresses IN (0, 1)),
    host_address TEXT NOT NULL DEFAULT '',
    host_node_id TEXT NOT NULL DEFAULT '',
    root_public_key BLOB,
    own_certificate BLOB,
    revocation_list BLOB,
    revocation_seq BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
, revoked_at BIGINT NOT NULL DEFAULT 0);
CREATE TABLE peernet_invites (
    network_id TEXT NOT NULL REFERENCES peernet_networks(network_id) ON DELETE CASCADE,
    code_hash TEXT NOT NULL,
    alias TEXT NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT,
    used_by TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (network_id, code_hash)
);
CREATE TABLE peernet_members (
    network_id TEXT NOT NULL REFERENCES peernet_networks(network_id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    alias TEXT NOT NULL DEFAULT '',
    joined_at BIGINT NOT NULL,
    cert_issued_at BIGINT NOT NULL,
    cert_expires_at BIGINT NOT NULL,
    revoked_at BIGINT,
    PRIMARY KEY (network_id, node_id)
);
CREATE TABLE peernet_peers (
    network_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    address TEXT NOT NULL,
    source TEXT NOT NULL,
    verified INTEGER NOT NULL DEFAULT 0,
    first_seen BIGINT NOT NULL,
    last_seen BIGINT NOT NULL,
    last_success BIGINT NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    next_attempt BIGINT NOT NULL DEFAULT 0,
    candidate_address TEXT NOT NULL DEFAULT '',
    changed_node_id TEXT NOT NULL DEFAULT '', first_verified BIGINT NOT NULL DEFAULT 0, connected_ip TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (network_id, node_id)
);
CREATE TABLE peernet_records (
    network_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    content_hash TEXT NOT NULL,
    release_id TEXT NOT NULL,
    file_id TEXT NOT NULL DEFAULT '',
    publisher_node_id TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    received_at BIGINT NOT NULL,
    source INTEGER NOT NULL CHECK (source IN (0, 1)),
    healthy INTEGER CHECK (healthy IN (0, 1)),
    backbones TEXT NOT NULL DEFAULT '',
    checked_at BIGINT NOT NULL DEFAULT 0,
    imdb_id TEXT NOT NULL DEFAULT '',
    season INTEGER,
    episode INTEGER,
    title TEXT NOT NULL DEFAULT '',
    total_size BIGINT NOT NULL DEFAULT 0,
    payload BLOB NOT NULL CHECK (length(payload) <= 2048), relayer_node_id TEXT NOT NULL DEFAULT '', segments_checked BIGINT NOT NULL DEFAULT 0, total_segments BIGINT NOT NULL DEFAULT 0, release_scheme INTEGER NOT NULL DEFAULT 1, bundle_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (network_id, seq)
);
CREATE TABLE peernet_record_counters (
    network_id TEXT PRIMARY KEY,
    next_seq BIGINT NOT NULL
);
CREATE TABLE peernet_sync_cursors (
    network_id TEXT NOT NULL,
    peer_node_id TEXT NOT NULL,
    pulled_seq BIGINT NOT NULL DEFAULT 0,
    pushed_seq BIGINT NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL, remote_epoch TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (network_id, peer_node_id)
);
CREATE TABLE peernet_record_epochs (
    network_id TEXT PRIMARY KEY,
    epoch TEXT NOT NULL
);
CREATE TABLE peernet_publish_state (
    network_id TEXT NOT NULL,
    kind INTEGER NOT NULL,
    release_id TEXT NOT NULL,
    file_id TEXT NOT NULL DEFAULT '',
    published_at BIGINT NOT NULL,
    checked_at BIGINT NOT NULL DEFAULT 0,
    verdict INTEGER NOT NULL DEFAULT 0, origin_category TEXT NOT NULL DEFAULT '', origin_indexer TEXT NOT NULL DEFAULT '', bundle_id TEXT NOT NULL DEFAULT '', bundle_level INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (network_id, kind, release_id, file_id)
);
CREATE TABLE peernet_record_counts (
    network_id TEXT NOT NULL,
    scope INTEGER NOT NULL,
    key TEXT NOT NULL,
    n BIGINT NOT NULL,
    PRIMARY KEY (network_id, scope, key)
);
CREATE TABLE peernet_bundle_imports (
    file_path TEXT NOT NULL PRIMARY KEY,
    file_id TEXT NOT NULL,
    release_id TEXT NOT NULL,
    network_id TEXT NOT NULL,
    publisher_id TEXT NOT NULL,
    queue_id BIGINT NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'pending',
    arr_owed INTEGER NOT NULL DEFAULT 0,
    arr_notified INTEGER NOT NULL DEFAULT 0,
    category TEXT NOT NULL DEFAULT '',
    target_path TEXT NOT NULL DEFAULT '',
    resulting_path TEXT NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
, committed INTEGER NOT NULL DEFAULT 1, bundle_id TEXT NOT NULL DEFAULT '', parts TEXT);
CREATE TABLE peernet_password_origin (
    file_id TEXT NOT NULL PRIMARY KEY,
    recorded_at BIGINT NOT NULL
);
CREATE TABLE peernet_failed_bundles (
    bundle_id TEXT NOT NULL PRIMARY KEY,
    release_id TEXT NOT NULL,
    failed_at INTEGER NOT NULL
);
PRAGMA writable_schema=ON;
CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);
DELETE FROM sqlite_sequence;
INSERT INTO sqlite_sequence VALUES('goose_db_version',67);
INSERT INTO sqlite_sequence VALUES('queue_stats',1);
INSERT INTO sqlite_sequence VALUES('media_files',0);
INSERT INTO sqlite_sequence VALUES('file_health',2);
INSERT INTO sqlite_sequence VALUES('import_queue',3);
INSERT INTO sqlite_sequence VALUES('import_history',3);
INSERT INTO sqlite_sequence VALUES('users',1);
CREATE TRIGGER update_file_health_timestamp
AFTER UPDATE ON file_health
BEGIN
    UPDATE file_health SET updated_at = CURRENT_TIMESTAMP WHERE id = NEW.id;
END;
CREATE INDEX idx_users_user_id ON users(user_id);
CREATE INDEX idx_users_provider ON users(provider);
CREATE INDEX idx_users_email ON users(email);
CREATE INDEX idx_users_email_login ON users(email) WHERE email IS NOT NULL;
CREATE INDEX idx_users_api_key ON users(api_key);
CREATE INDEX idx_import_history_completed ON import_history(completed_at DESC);
CREATE INDEX idx_import_history_file_name ON import_history(file_name);
CREATE INDEX idx_history_download_id ON import_history(download_id);
CREATE INDEX idx_provider_hourly_stats_provider ON provider_hourly_stats(provider_id);
CREATE INDEX idx_media_files_file_path ON media_files(file_path);
CREATE INDEX idx_media_files_instance ON media_files(instance_name, instance_type);
CREATE INDEX idx_media_files_external ON media_files(instance_name, instance_type, external_id);
CREATE INDEX idx_import_migrations_status ON import_migrations(source, status);
CREATE INDEX idx_import_migrations_queue  ON import_migrations(queue_item_id);
CREATE INDEX idx_provider_speed_tests_history_provider_id ON provider_speed_tests_history(provider_id);
CREATE INDEX idx_provider_speed_tests_history_created_at ON provider_speed_tests_history(created_at);
CREATE INDEX idx_indexer_stats_name ON indexer_import_stats(indexer);
CREATE INDEX idx_indexer_stats_created ON indexer_import_stats(created_at);
CREATE INDEX idx_indexer_stats_download_id ON indexer_import_stats(download_id);
CREATE INDEX idx_import_history_indexer ON import_history(indexer);
CREATE INDEX idx_file_health_status ON file_health(status);
CREATE INDEX idx_file_health_path ON file_health(file_path);
CREATE INDEX idx_file_health_source ON file_health(source_nzb_path);
CREATE INDEX idx_file_health_updated ON file_health(updated_at);
CREATE INDEX idx_file_health_library_path ON file_health(library_path);
CREATE INDEX idx_file_health_masked ON file_health(is_masked) WHERE is_masked = TRUE;
CREATE INDEX idx_file_health_indexer ON file_health(indexer);
CREATE INDEX idx_file_health_release_date
    ON file_health(release_date)
    WHERE release_date IS NOT NULL;
CREATE INDEX idx_file_health_scheduled
    ON file_health(scheduled_check_at)
    WHERE scheduled_check_at IS NOT NULL;
CREATE INDEX idx_file_health_due
    ON file_health(priority DESC, scheduled_check_at ASC)
    WHERE scheduled_check_at IS NOT NULL;
CREATE INDEX idx_file_health_download_id ON file_health(download_id);
CREATE INDEX idx_par2_repair_due ON par2_repair_jobs(status, next_attempt_at);
CREATE UNIQUE INDEX idx_par2_repair_active ON par2_repair_jobs(file_path)
    WHERE status IN ('pending','running') AND file_path <> '';
CREATE UNIQUE INDEX idx_par2_repair_active_nzb ON par2_repair_jobs(nzb_path)
    WHERE status IN ('pending','running') AND nzb_path IS NOT NULL;
CREATE INDEX idx_queue_status_priority ON import_queue(status, priority, created_at);
CREATE INDEX idx_queue_batch_id ON import_queue(batch_id);
CREATE INDEX idx_queue_status ON import_queue(status);
CREATE INDEX idx_queue_retry ON import_queue(status, retry_count, max_retries);
CREATE INDEX idx_queue_nzb_path ON import_queue(nzb_path);
CREATE INDEX idx_import_queue_category ON import_queue(category);
CREATE INDEX idx_queue_file_size ON import_queue(file_size);
CREATE INDEX idx_import_queue_nzbdav_id ON import_queue(json_extract(metadata, '$.nzbdav_id'));
CREATE INDEX idx_queue_download_id ON import_queue(download_id);
CREATE INDEX idx_queue_status_updated ON import_queue(status, updated_at);
CREATE INDEX idx_import_queue_indexer ON import_queue(indexer);
CREATE UNIQUE INDEX idx_par2_repair_active_release ON par2_repair_jobs(release_ref)
	WHERE status IN ('pending','running') AND release_ref IS NOT NULL;
CREATE INDEX idx_import_history_nzb_id ON import_history(nzb_id);
CREATE INDEX idx_duplicate_lookup_name_size ON duplicate_lookup_catalog(original_name, file_size);
CREATE INDEX idx_peernet_content_file_id ON peernet_content_index(file_id);
CREATE INDEX idx_peernet_content_release_id ON peernet_content_index(release_id);
CREATE INDEX idx_peernet_peers_due ON peernet_peers(network_id, next_attempt);
CREATE INDEX idx_peernet_peers_address ON peernet_peers(network_id, address);
CREATE UNIQUE INDEX idx_peernet_records_hash ON peernet_records(network_id, content_hash);
CREATE UNIQUE INDEX idx_peernet_records_key ON peernet_records(network_id, publisher_node_id, kind, release_id, file_id);
CREATE INDEX idx_peernet_records_release ON peernet_records(network_id, release_id, kind);
CREATE INDEX idx_peernet_records_media ON peernet_records(network_id, imdb_id, season, episode);
CREATE INDEX idx_peernet_records_publisher ON peernet_records(network_id, publisher_node_id);
CREATE INDEX idx_peernet_records_source ON peernet_records(network_id, source, seq);
CREATE INDEX idx_peernet_records_expires ON peernet_records(expires_at);
CREATE INDEX idx_peernet_publish_state_release ON peernet_publish_state(release_id);
CREATE INDEX idx_peernet_publish_state_due ON peernet_publish_state(kind, published_at);
CREATE INDEX idx_peernet_records_relayer ON peernet_records(network_id, relayer_node_id, seq);
CREATE INDEX idx_peernet_records_net_expires ON peernet_records(network_id, expires_at, seq);
CREATE INDEX idx_peernet_record_counts_n ON peernet_record_counts(network_id, scope, n);
CREATE INDEX idx_import_history_virtual_path ON import_history(virtual_path);
CREATE INDEX idx_peernet_publish_state_origin_category ON peernet_publish_state(origin_category);
CREATE INDEX idx_peernet_publish_state_origin_indexer ON peernet_publish_state(origin_indexer);
CREATE INDEX idx_peernet_content_group ON peernet_content_index(group_key) WHERE group_key <> '';
CREATE INDEX idx_peernet_records_file ON peernet_records(network_id, file_id, kind);
CREATE INDEX idx_peernet_publish_state_bundle ON peernet_publish_state(network_id, bundle_id) WHERE bundle_id <> '';
CREATE INDEX idx_peernet_bundle_imports_queue ON peernet_bundle_imports(queue_id) WHERE queue_id <> 0;
CREATE INDEX idx_peernet_bundle_imports_release ON peernet_bundle_imports(release_id);
CREATE INDEX idx_import_queue_peer_hold ON import_queue(peer_hold) WHERE peer_hold <> 0;
CREATE INDEX idx_peernet_failed_bundles_failed_at ON peernet_failed_bundles(failed_at);
CREATE INDEX idx_queue_content_identity ON import_queue(content_identity, file_size);
PRAGMA writable_schema=OFF;
COMMIT;
