// What the settings search finds, and where a link to a setting goes. Pure, so Node runs it as it is: `npm test`.
//
// Each row points at messages the page already uses, so a wording fix reaches the search by itself. `tsc` fails when a
// setting of the generated schema has no row here. `e2e/settings-search.spec.ts` follows every row to its control, and
// fails when a page has a control without a row.
import type { Schemas } from "./api/client";
import type { MessageKey } from "./i18n";
import { BUCKET_EXPERIMENT, bucketVisibility } from "./par2-bucket.ts";

type View = Pick<Schemas["SettingsView"], "experiments" | "env_experiments" | "restart_required" | "settings">;

export type Group = "sources" | "delivery" | "automation" | "system";

/** The shown name of each group. The group ID, not its name, keys and filters the lists. */
export const groupLabels: Record<Group, MessageKey> = {
  sources: "settings.group.sources",
  delivery: "settings.group.delivery",
  automation: "settings.group.automation",
  system: "settings.group.system",
};

export const categories = [
  { group: "sources", slug: "providers" },
  { group: "sources", slug: "debrid" },
  { group: "delivery", slug: "webdav" },
  { group: "delivery", slug: "mount" },
  { group: "delivery", slug: "performance" },
  { group: "automation", slug: "arr" },
  { group: "automation", slug: "library" },
  { group: "automation", slug: "imports" },
  { group: "automation", slug: "health" },
  { group: "automation", slug: "download-client" },
  { group: "automation", slug: "notifications" },
  { group: "system", slug: "access" },
  { group: "system", slug: "network" },
  { group: "system", slug: "database" },
  { group: "system", slug: "backups" },
  { group: "system", slug: "maintenance" },
  { group: "system", slug: "experiments" },
] as const satisfies readonly { group: Group; slug: string }[];

export type Slug = (typeof categories)[number]["slug"];

/** The shown name of each category. */
export const categoryTitles: Record<Slug, MessageKey> = {
  providers: "settings.category.providers.name",
  debrid: "settings.category.debrid.title",
  webdav: "settings.category.webdav.title",
  mount: "settings.category.mount.title",
  performance: "settings.category.performance.title",
  arr: "settings.category.arr.title",
  library: "settings.category.library.title",
  imports: "settings.category.imports.title",
  health: "settings.category.health.title",
  "download-client": "settings.category.download_client.title",
  notifications: "settings.category.notifications.title",
  access: "settings.category.access.title",
  network: "settings.category.network.title",
  database: "settings.category.database.title",
  backups: "settings.category.backups.title",
  maintenance: "settings.category.maintenance.title",
  experiments: "settings.category.experiments.title",
};

/** The line under each category name. */
export const categoryDescriptions: Record<Slug, MessageKey> = {
  providers: "settings.category.providers.description",
  debrid: "settings.category.debrid.description",
  webdav: "settings.category.webdav.overview",
  mount: "settings.category.mount.description",
  performance: "settings.category.performance.description",
  arr: "settings.category.arr.purpose",
  library: "settings.category.library.description",
  imports: "settings.category.imports.description",
  health: "settings.category.health.description",
  "download-client": "settings.category.download_client.summary",
  notifications: "settings.category.notifications.description",
  access: "settings.category.access.description",
  network: "settings.category.network.description",
  database: "settings.category.database.description",
  backups: "settings.category.backups.description",
  maintenance: "settings.category.maintenance.description",
  experiments: "settings.category.experiments.overview",
};

/** Things without a row of their own. A name counts like a search word, and a hint like any other hint. */
interface Holds {
  names: MessageKey[];
  hints?: MessageKey[];
}

/** What a page shows without a row: buttons, and addresses that are only copied. */
const pageMatches: Partial<Record<Slug, Holds>> = {
  providers: { names: ["providers.add", "providers.test.title_speed"], hints: ["providers.backbones.tip"] },
  debrid: { names: ["debrid.add", "debrid.reconnect"] },
  webdav: { names: ["settings.webdav.address"] },
  library: { names: ["settings.library.strm.address"], hints: ["settings.library.strm.address_hint"] },
  "download-client": { names: ["settings.sab.host", "settings.sab.port", "settings.sab.ssl", "settings.sab.url_base"] },
  access: {
    names: ["settings.access.api.label", "settings.access.api.docs", "settings.access.api.spec", "settings.access.api.browser"],
    hints: ["settings.access.api.hint", "settings.access.api.hint_no_browser"],
  },
  backups: { names: ["backups.upload.button", "backups.postgres.title"], hints: ["backups.postgres.intro"] },
};

/** Where the fields of a sheet are, for a result that is found by one. */
const sheetPlaces: Record<string, MessageKey> = {
  providers: "settings.search.within.provider",
  debrid: "settings.search.within.debrid",
  "download-client": "settings.search.within.torrent_client",
  arr: "settings.search.within.arr",
  notifications: "settings.search.within.notification",
} satisfies Partial<Record<Slug, MessageKey>>;

/** The fields of the sheets, which have no place to link to. No check covers this list, so add a new field by hand. */
const sheetMatches: Partial<Record<Slug, Holds>> = {
  providers: {
    names: [
      "providers.sheet.profile",
      "providers.sheet.server",
      "providers.sheet.custom",
      "providers.sheet.hostname",
      "providers.sheet.port",
      "providers.sheet.tls",
      "providers.sheet.backbone",
      "providers.sheet.name",
      "providers.sheet.username",
      "providers.sheet.password",
      "providers.sheet.connections",
      "providers.sheet.quota",
      "providers.sheet.quota_gb",
      "providers.sheet.quota_period",
      "providers.sheet.period_monthly",
      "providers.sheet.period_block",
      "providers.sheet.reset_day",
      "providers.sheet.pipeline",
    ],
    hints: ["providers.sheet.connections_hint", "providers.sheet.pipeline_effect"],
  },
  debrid: {
    names: ["debrid.sheet.service", "debrid.sign_in.label", "debrid.sheet.token", "debrid.sheet.name", "debrid.facts.title"],
    hints: ["debrid.sheet.enabled_hint"],
  },
  "download-client": {
    names: [
      "torrent_clients.sheet.name",
      "torrent_clients.username",
      "torrent_clients.password",
      "torrent_clients.sheet.account",
      "torrent_clients.policy.torbox.strict",
      "torrent_clients.policy.real_debrid.strict",
      "torrent_clients.policy.downloads",
    ],
  },
  arr: {
    names: ["arr.sheet.type", "arr.sheet.library", "arr.sheet.name", "arr.sheet.url", "arr.sheet.api_key", "arr.sheet.discovered"],
    hints: ["arr.sheet.purpose"],
  },
  notifications: {
    names: [
      "notifications.sheet.name",
      "notifications.sheet.service",
      "notifications.sheet.events",
      "notifications.service.discord.name",
      "notifications.service.gotify.name",
      "notifications.service.ntfy.name",
      "notifications.service.pushover.name",
      "notifications.service.slack.name",
      "notifications.service.telegram.name",
      "notifications.service.webhook.name",
      "notifications.event.health_action_needed.label",
      "notifications.event.health_recovered.label",
      "notifications.event.provider_recovered.label",
      "notifications.event.provider_unavailable.label",
      "notifications.event.queue_import_completed.label",
      "notifications.event.queue_import_failed.label",
      "notifications.field.discord_url.label",
      "notifications.field.gotify_token.label",
      "notifications.field.gotify_url.label",
      "notifications.field.ntfy_token.label",
      "notifications.field.ntfy_topic.label",
      "notifications.field.pushover_token.label",
      "notifications.field.pushover_user_key.label",
      "notifications.field.telegram_chat_id.label",
      "notifications.field.telegram_token.label",
      "notifications.field.telegram_topic_id.label",
      "notifications.field.webhook_secret.label",
      "notifications.sheet.private.label",
    ],
  },
};

type Paths<T, Prefix extends string = ""> = {
  [K in keyof T & string]: NonNullable<T[K]> extends string | number | boolean | readonly unknown[]
    ? `${Prefix}${K}`
    : Paths<NonNullable<T[K]>, `${Prefix}${K}.`>;
}[keyof T & string];

/** The dotted path of every setting, such as `queue.concurrency`. */
type SettingPath = Paths<Schemas["Settings"]>;

/** Controls that are not a setting of their own. */
type Extra = "backup-list" | "database-move" | "download-speed" | "password";

type Job = Schemas["MaintenanceJob"];
type RowKey = SettingPath | Job | Extra;

interface Row {
  category: Slug;
  /** The element the link focuses: a control, or a `SettingGroup`. */
  id: string;
  label: MessageKey;
  /** The title of the panel or group it is in, or the label of `under` where that says more. */
  panel?: MessageKey;
  /** The control on the same page that shows this one, and takes the link while it does not. */
  under?: string;
  /** Exists only with the repair bucket: its `settings` on Health, or the `job` that runs while the experiment is on. */
  bucket?: "settings" | "job";
  /** More text about it: hints, tips and choices. */
  match?: MessageKey[];
}

const ADVANCED = "common.advanced_settings";

/**
 * Every setting and job, in the order of the pages. The name of a category or of another row: found as that one, because
 * it has no place of its own. `null`: not on any page.
 */
export const rows: Record<RowKey, Row | Slug | RowKey | null> = {
  // Providers
  providers: "providers",
  "network.provider_proxy.enabled": {
    category: "providers",
    id: "provider-proxy",
    label: "providers.proxy.name",
    panel: "providers.proxy.panel",
    match: ["providers.proxy.description", "providers.proxy.host", "providers.proxy.port", "providers.proxy.username", "providers.proxy.password"],
  },
  "network.provider_proxy.host": "network.provider_proxy.enabled",
  "network.provider_proxy.port": "network.provider_proxy.enabled",
  "network.provider_proxy.username": "network.provider_proxy.enabled",
  "network.provider_proxy.password": "network.provider_proxy.enabled",

  // Debrid
  "debrid.accounts": "debrid",

  // WebDAV
  "webdav.user": { category: "webdav", id: "dav-user", label: "settings.webdav.user", panel: "settings.webdav.connection" },
  "webdav.password": { category: "webdav", id: "dav-password", label: "settings.webdav.password", panel: "settings.webdav.connection" },
  "webdav.download_key": {
    category: "webdav",
    id: "dav-download-key",
    label: "settings.webdav.download_key",
    panel: "settings.webdav.links",
    match: ["settings.webdav.download_key_hint"],
  },
  "rclone_rc.enabled": {
    category: "webdav",
    id: "rclone-rc-enabled",
    label: "settings.webdav.rclone_notify",
    panel: "settings.webdav.rclone",
    match: ["settings.webdav.rclone_notify_hint"],
  },
  "rclone_rc.url": {
    category: "webdav",
    id: "rclone-rc-url",
    label: "settings.webdav.rc_url",
    panel: "settings.webdav.rclone",
    under: "rclone-rc-enabled",
  },
  "rclone_rc.fs": {
    category: "webdav",
    id: "rclone-rc-fs",
    label: "settings.webdav.rc_fs",
    panel: "settings.webdav.rclone",
    under: "rclone-rc-enabled",
  },
  "rclone_rc.user": {
    category: "webdav",
    id: "rclone-rc-user",
    label: "settings.webdav.rc_user",
    panel: "settings.webdav.rclone",
    under: "rclone-rc-enabled",
  },
  "rclone_rc.password": {
    category: "webdav",
    id: "rclone-rc-password",
    label: "settings.webdav.rc_password",
    panel: "settings.webdav.rclone",
    under: "rclone-rc-enabled",
  },
  "webdav.client_delete": {
    category: "webdav",
    id: "dav-client-delete",
    label: "settings.webdav.client_delete",
    panel: ADVANCED,
    match: [
      "settings.webdav.advanced",
      "settings.webdav.client_delete_hint",
      "settings.webdav.client_delete_scope",
      "settings.webdav.client_delete_limits",
      "settings.webdav.client_delete_history",
    ],
  },

  // Mount
  "mount.fuse": {
    category: "mount",
    id: "mount-fuse",
    label: "settings.mount.fuse",
    match: ["settings.mount.fuse_hint", "settings.mount.fuse_deletions"],
  },
  "mount.dir": { category: "mount", id: "mount-dir", label: "settings.mount.dir", match: ["settings.mount.dir_hint"] },
  "mount.epoch_times": {
    category: "mount",
    id: "mount-epoch-times",
    label: "settings.mount.epoch",
    panel: ADVANCED,
    match: ["settings.mount.advanced", "settings.mount.epoch_hint"],
  },

  // Performance
  "performance.preset": {
    category: "performance",
    id: "performance-preset",
    label: "performance.preset.label",
    match: [
      "performance.preset.balanced",
      "performance.preset_blurb.balanced",
      "performance.preset.max_playback",
      "performance.preset_blurb.max_playback",
      "performance.preset.low_resources",
      "performance.preset_blurb.low_resources",
    ],
  },
  "performance.read_ahead_mb": {
    category: "performance",
    id: "read-ahead",
    label: "performance.read_ahead.label",
    panel: "performance.cache.title",
    match: ["performance.read_ahead.tip", "performance.video_time"],
  },
  "performance.memory_cache_enabled": {
    category: "performance",
    id: "memory-cache",
    label: "performance.memory_cache.label",
    panel: "performance.cache.title",
    match: ["performance.memory_cache.hint"],
  },
  "performance.memory_cache_mb": {
    category: "performance",
    id: "memory-cache-size",
    label: "performance.memory_cache.size",
    panel: "performance.cache.title",
    under: "memory-cache",
    match: ["performance.video_time_in_use"],
  },
  "performance.disk_cache_enabled": {
    category: "performance",
    id: "disk-cache",
    label: "performance.disk_cache.label",
    panel: "performance.cache.title",
    match: ["performance.disk_cache.hint"],
  },
  "performance.disk_cache_dir": {
    category: "performance",
    id: "disk-cache-dir",
    label: "performance.disk_cache.dir",
    panel: "performance.disk_cache.label",
    under: "disk-cache",
    match: ["performance.disk_cache.dir_hint", "performance.disk_cache.dir_free"],
  },
  "performance.disk_cache_gb": {
    category: "performance",
    id: "disk-cache-size",
    label: "performance.disk_cache.size",
    panel: "performance.disk_cache.label",
    under: "disk-cache",
    match: ["performance.disk_cache.size_hint"],
  },
  "performance.disk_cache_max_age_hours": {
    category: "performance",
    id: "disk-cache-age",
    label: "performance.disk_cache.age",
    panel: "performance.disk_cache.label",
    under: "disk-cache",
    match: ["performance.disk_cache.age_unit", "performance.disk_cache.age_hint"],
  },
  "network.download_limit_mb_per_s": {
    category: "performance",
    id: "download-limit",
    label: "performance.download.limit",
    panel: "performance.download.title",
    match: ["performance.download.limit_hint"],
  },
  "download-speed": {
    category: "performance",
    id: "download-limit-speed",
    label: "performance.download.slider",
    panel: "performance.download.title",
    under: "download-limit",
    match: ["performance.download.speed_hint"],
  },
  "performance.read_ahead_memory_mb": {
    category: "performance",
    id: "read-ahead-memory",
    label: "performance.advanced.read_ahead_memory",
    panel: ADVANCED,
    match: ["performance.advanced.read_ahead_memory_effect"],
  },
  "performance.fuse_max_readahead_kb": {
    category: "performance",
    id: "fuse-readahead",
    label: "performance.advanced.fuse_readahead",
    panel: ADVANCED,
    match: ["performance.advanced.summary", "performance.advanced.fuse_readahead_effect"],
  },
  "performance.fuse_max_background": {
    category: "performance",
    id: "fuse-background",
    label: "performance.advanced.fuse_background",
    panel: ADVANCED,
    match: ["performance.advanced.summary", "performance.advanced.fuse_background_effect"],
  },

  // Arr instances
  arr_instances: "arr",

  // Library
  "imports.strategy": {
    category: "library",
    id: "import-strategy",
    label: "settings.library.strategy.label",
    match: [
      "settings.library.strategy.symlinks.title",
      "settings.library.strategy.symlinks.blurb",
      "settings.library.strategy.note_symlinks",
      "settings.library.strategy.strm.title",
      "settings.library.strategy.strm.blurb",
      "settings.library.strategy.note_strm",
    ],
  },
  "imports.library_dirs": {
    category: "library",
    id: "library-dirs",
    label: "settings.library.dirs.label",
    panel: "settings.library.dirs.panel",
    match: ["settings.library.dirs.hint", "settings.library.dirs.tip", "settings.library.dirs.here", "settings.library.dirs.arr"],
  },
  "imports.strm_dir": {
    category: "library",
    id: "strm-dir",
    label: "settings.library.strm.dir",
    panel: "settings.library.strm.panel",
    under: "import-strategy",
    match: ["settings.library.strm.dir_hint"],
  },
  "imports.strm_key": {
    category: "library",
    id: "strm-key",
    label: "settings.library.strm.key",
    panel: "settings.library.strm.panel",
    under: "import-strategy",
    match: ["settings.library.strm.key_hint", "settings.library.strm.key_tip", "settings.library.strm.new_key"],
  },

  // Imports
  "queue.concurrency": {
    category: "imports",
    id: "queue-concurrency",
    label: "settings.imports.concurrency",
    panel: "settings.imports.panel",
    match: ["settings.imports.concurrency_hint", "settings.imports.concurrency_tip"],
  },
  "queue.extra_blocklist": {
    category: "imports",
    id: "blocked-files",
    label: "settings.imports.blocklist",
    panel: "settings.imports.panel",
    match: ["settings.imports.blocklist_hint"],
  },
  "arr.queue_management": {
    category: "imports",
    id: "queue-management",
    label: "settings.imports.clear_stuck",
    panel: "settings.imports.arr_queue",
    match: ["settings.imports.clear_stuck_effect", "settings.imports.clear_stuck_tip"],
  },
  "health.import_check_percent": {
    category: "imports",
    id: "health-import-percent",
    label: "settings.imports.sample",
    panel: ADVANCED,
    match: ["settings.imports.sample_cost"],
  },
  "queue.verify_article_offsets": {
    category: "imports",
    id: "queue-verify-article-offsets",
    label: "settings.imports.verify_offsets",
    panel: ADVANCED,
    match: ["settings.imports.verify_offsets_hint"],
  },
  "queue.nzb_user_agent": {
    category: "imports",
    id: "queue-nzb-user-agent",
    label: "settings.imports.user_agent",
    panel: ADVANCED,
    match: ["settings.imports.user_agent_hint"],
  },
  "queue.history_retention_days": {
    category: "imports",
    id: "queue-history",
    label: "settings.imports.history",
    panel: ADVANCED,
    match: ["settings.imports.history_hint", "settings.imports.history_never", "settings.imports.history_unlimited"],
  },
  "queue.nzb_retention_days": {
    category: "imports",
    id: "queue-retention",
    label: "settings.imports.retention",
    panel: ADVANCED,
    match: ["settings.imports.nzb_counted", "settings.imports.retention_none", "settings.imports.nzb_reuse"],
  },

  // Health monitoring
  "health.enabled": {
    category: "health",
    id: "health-enabled",
    label: "settings.health.routine",
    panel: "settings.health.checks",
    match: ["settings.health.routine_hint"],
  },
  "health.media_probe": {
    category: "health",
    id: "health-media",
    label: "settings.health.media",
    panel: "settings.health.checks",
    match: ["settings.health.media_hint", "settings.health.media_tip"],
  },
  "health.auto_repair": {
    category: "health",
    id: "health-repair",
    label: "settings.health.auto_repair",
    panel: "settings.health.repair",
    match: ["settings.health.auto_repair_hint", "settings.health.auto_repair_torrents"],
  },
  "health.unowned_action": {
    category: "health",
    id: "health-unowned",
    label: "settings.health.unowned",
    panel: "settings.health.repair",
    under: "health-repair",
    match: ["settings.health.unowned_hint", "settings.health.unowned_delete", "settings.health.unowned_keep"],
  },
  "health.degraded_tolerance": {
    category: "health",
    id: "health-tolerance",
    label: "settings.health.tolerance",
    panel: "settings.health.repair",
    match: ["settings.health.tolerance_hint"],
  },
  "health.check_percent": {
    category: "health",
    id: "health-percent",
    label: "settings.health.sample",
    panel: ADVANCED,
    match: ["settings.health.sample_cost"],
  },
  "health.par2_repair": {
    category: "health",
    id: "health-par2",
    label: "settings.health.par2",
    panel: ADVANCED,
    match: [
      "settings.health.par2_cost",
      "settings.health.par2_imports",
      "settings.health.par2_library",
      "settings.health.par2_limits",
      "settings.health.par2_saved",
      "settings.health.par2_storage",
    ],
  },
  "par2_bucket.enabled": {
    category: "health",
    id: "bucket-enabled",
    label: "settings.par2_bucket.store",
    panel: "settings.par2_bucket.storage_experimental",
    bucket: "settings",
    match: ["settings.par2_bucket.store_hint"],
  },
  "par2_bucket.save_recovery": {
    category: "health",
    id: "bucket-recovery",
    label: "settings.par2_bucket.recovery",
    panel: "settings.par2_bucket.storage_experimental",
    bucket: "settings",
    match: ["settings.par2_bucket.recovery_hint", "settings.par2_bucket.recovery_needs_store"],
  },
  "par2_bucket.endpoint": {
    category: "health",
    id: "bucket-endpoint",
    label: "settings.par2_bucket.endpoint",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.endpoint_hint"],
  },
  "par2_bucket.bucket": {
    category: "health",
    id: "bucket-name",
    label: "settings.par2_bucket.bucket",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.bucket_hint"],
  },
  "par2_bucket.region": {
    category: "health",
    id: "bucket-region",
    label: "settings.par2_bucket.region",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.region_hint"],
  },
  "par2_bucket.prefix": {
    category: "health",
    id: "bucket-prefix",
    label: "settings.par2_bucket.prefix",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.prefix_hint"],
  },
  "par2_bucket.path_style": {
    category: "health",
    id: "bucket-path-style",
    label: "settings.par2_bucket.path_style",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.path_style_hint"],
  },
  "par2_bucket.access_key_id": {
    category: "health",
    id: "bucket-key-id",
    label: "settings.par2_bucket.key_id",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
    match: ["settings.par2_bucket.keys_hint"],
  },
  "par2_bucket.secret_access_key": {
    category: "health",
    id: "bucket-secret",
    label: "settings.par2_bucket.secret",
    panel: "settings.par2_bucket.connection",
    bucket: "settings",
  },

  // Download client
  "sab.api_key": {
    category: "download-client",
    id: "sab-key",
    label: "settings.sab.api_key",
    panel: "settings.sab.arr_access",
    match: ["settings.sab.api_key_access"],
  },
  "sab.unread_api_key": {
    category: "download-client",
    id: "sab-unread-key",
    label: "settings.sab.unread_key",
    panel: "settings.sab.streaming_access",
    match: ["settings.sab.unread_key_access"],
  },
  "sab.categories": {
    category: "download-client",
    id: "categories",
    label: "settings.sab.categories",
    panel: "settings.sab.categories_scope",
    match: ["settings.sab.categories_hint"],
  },
  "sab.manual_category": {
    category: "download-client",
    id: "manual-category",
    label: "settings.sab.default_category",
    panel: "settings.sab.categories_scope",
    match: ["settings.sab.default_category_about"],
  },
  "torrents.clients": {
    category: "download-client",
    id: "torrent-clients",
    label: "torrent_clients.title",
    match: [
      "torrent_clients.description",
      "torrent_clients.how.one_each",
      "torrent_clients.how.refusal",
      "torrent_clients.policy.torbox.strict_blurb",
      "torrent_clients.policy.torbox.downloads_blurb",
      "torrent_clients.policy.real_debrid.strict_blurb",
      "torrent_clients.policy.real_debrid.downloads_blurb",
    ],
  },

  // Notifications
  notification_destinations: "notifications",

  // Access
  "auth.mode": {
    category: "access",
    id: "sign-in-mode",
    label: "settings.access.mode.label",
    panel: "settings.access.sign_in",
    match: [
      "settings.access.mode.required",
      "settings.access.mode.required_description",
      "settings.access.mode.local",
      "settings.access.mode.local_description",
      "settings.access.mode.disabled",
      "settings.access.mode.disabled_description",
    ],
  },
  password: {
    category: "access",
    id: "account-password",
    label: "settings.access.password.label",
    panel: "settings.access.sign_in",
    match: [
      "settings.access.password.change",
      "settings.access.password.hint",
      "settings.access.password.no_account",
      "settings.access.password.no_account_sso",
    ],
  },
  "auth.oidc.display_name": {
    category: "access",
    id: "oidc-display-name",
    label: "settings.access.sso.display_name",
    panel: "settings.access.sso.panel",
    match: ["settings.access.sso.display_name_hint"],
  },
  "auth.oidc.issuer": {
    category: "access",
    id: "oidc-issuer",
    label: "settings.access.sso.issuer",
    panel: "settings.access.sso.panel",
    match: ["settings.access.sso.issuer_hint", "settings.access.sso.issuer_tip"],
  },
  "auth.oidc.client_id": { category: "access", id: "oidc-client-id", label: "settings.access.sso.client_id", panel: "settings.access.sso.panel" },
  "auth.oidc.client_secret": {
    category: "access",
    id: "oidc-client-secret",
    label: "settings.access.sso.client_secret",
    panel: "settings.access.sso.panel",
  },
  "auth.oidc.redirect_uri": {
    category: "access",
    id: "oidc-redirect-uri",
    label: "settings.access.sso.redirect_uri",
    panel: "settings.access.sso.panel",
    match: ["settings.access.sso.redirect_uri_hint"],
  },
  // Without an admin account there is no password to sign in with, which Password says.
  "auth.local_login": {
    category: "access",
    id: "local-login",
    label: "settings.access.local_login.label",
    panel: "settings.access.sso.panel",
    under: "account-password",
    match: ["settings.access.local_login.off", "settings.access.local_login.sso_off", "settings.access.local_login.unproven"],
  },
  "auth.oidc.scopes": {
    category: "access",
    id: "oidc-scopes",
    label: "settings.access.sso.scopes",
    panel: "settings.access.sso.panel",
    match: [ADVANCED, "settings.access.sso.scopes_hint"],
  },
  "auth.oidc.username_claim": {
    category: "access",
    id: "oidc-username-claim",
    label: "settings.access.sso.username_claim",
    panel: "settings.access.sso.panel",
    match: [ADVANCED, "settings.access.sso.username_claim_effect"],
  },
  "auth.api_key": {
    category: "access",
    id: "admin-key",
    label: "settings.access.api.key",
    panel: "settings.access.api.panel",
    match: ["settings.access.api.key_hint"],
  },
  "metrics.prometheus": {
    category: "access",
    id: "prometheus",
    label: "settings.access.prometheus",
    panel: "settings.access.api.panel",
    match: ["settings.access.prometheus_hint"],
  },
  "auth.session_key": null,

  // Network
  "network.public_url": {
    category: "network",
    id: "public-url",
    label: "settings.network.public_url",
    match: ["settings.network.public_url_hint", "settings.network.public_url_tip"],
  },
  "network.trusted_proxies": {
    category: "network",
    id: "trusted-proxies",
    label: "settings.network.proxies",
    match: ["settings.network.proxies_hint", "settings.network.proxies_tip"],
  },
  "update.check": {
    category: "network",
    id: "update-check",
    label: "settings.network.update_check",
    panel: "settings.network.updates",
    match: ["settings.network.update_check_hint"],
  },

  // Database
  "database-move": {
    category: "database",
    id: "database-url",
    label: "database.url.label",
    match: ["database.copy.button", "database.sqlite", "database.url.hint"],
  },

  // Backups
  "backup-database": {
    category: "backups",
    id: "card-backup-database",
    label: "maintenance.jobs.backup_database.title",
    match: ["maintenance.jobs.backup_database.blurb", "maintenance.jobs.backup_database.why", "maintenance.schedule.toggle"],
  },
  "backup-list": { category: "backups", id: "backup-list", label: "backups.list.title", match: ["backups.list.upload_hint"] },
  "maintenance.backup.keep": {
    category: "backups",
    id: "backup-keep",
    label: "backups.storage.keep",
    panel: "backups.storage.title",
    match: ["backups.storage.keep_hint"],
  },
  "maintenance.backup.dir": {
    category: "backups",
    id: "backup-dir",
    label: "backups.storage.dir",
    panel: "backups.storage.title",
    match: ["backups.storage.dir_hint"],
  },

  // Maintenance
  "maintenance.window.start": {
    category: "maintenance",
    id: "maintenance-window",
    label: "maintenance.window.label",
    match: ["maintenance.window.hint", "maintenance.window.start", "maintenance.window.end"],
  },
  "maintenance.window.end": "maintenance.window.start",
  "maintenance.scheduled": "maintenance",
  "remove-unlinked": {
    category: "maintenance",
    id: "card-remove-unlinked",
    label: "maintenance.jobs.remove_unlinked.title",
    match: ["maintenance.jobs.remove_unlinked.blurb", "maintenance.jobs.remove_unlinked.why", "maintenance.schedule.toggle"],
  },
  // Its card is there only once a torrent file is.
  "remove-unused-torrent-files": "maintenance",
  "remove-unread-downloads": {
    category: "maintenance",
    id: "card-remove-unread-downloads",
    label: "maintenance.jobs.remove_unread_downloads.title",
    match: [
      "maintenance.jobs.remove_unread_downloads.blurb_days",
      "maintenance.jobs.remove_unread_downloads.why",
      "maintenance.schedule.toggle",
    ],
  },
  "maintenance.unread_days": {
    category: "maintenance",
    id: "unread-days",
    label: "maintenance.unread.days",
    panel: "maintenance.jobs.remove_unread_downloads.title",
    match: ["maintenance.unread.days_hint"],
  },
  "maintenance.unread_categories": {
    category: "maintenance",
    id: "unread-categories",
    label: "maintenance.unread.categories",
    panel: "maintenance.jobs.remove_unread_downloads.title",
    match: ["maintenance.unread.categories_hint"],
  },
  "remove-dead-links": {
    category: "maintenance",
    id: "card-remove-dead-links",
    label: "maintenance.jobs.remove_dead_links.title",
    match: ["maintenance.jobs.remove_dead_links.blurb", "maintenance.jobs.remove_dead_links.why", "maintenance.schedule.toggle"],
  },
  "compact-database": {
    category: "maintenance",
    id: "card-compact-database",
    label: "maintenance.jobs.compact_database.title",
    match: ["maintenance.jobs.compact_database.blurb", "maintenance.jobs.compact_database.why"],
  },
  "fetch-recovery-data": {
    category: "maintenance",
    id: "card-fetch-recovery-data",
    label: "maintenance.jobs.fetch_recovery_data.title",
    bucket: "job",
    match: ["maintenance.jobs.fetch_recovery_data.blurb", "maintenance.jobs.fetch_recovery_data.why", "maintenance.schedule.toggle"],
  },
  "maintenance.recovery_download_mb": {
    category: "maintenance",
    id: "recovery-budget",
    label: "maintenance.recovery.budget",
    panel: "maintenance.jobs.fetch_recovery_data.title",
    bucket: "job",
    match: ["maintenance.recovery.budget_hint"],
  },

  // Experiments: the server names them, so `entries` adds one row for each.
  experiments: "experiments",
};

/** Words people type for a row or a category that its other text lacks: one message each, separated by commas. */
const searchWords: Record<string, MessageKey> = {
  access: "settings.search.words.access",
  arr: "settings.search.words.arr",
  "download-client": "settings.search.words.download_client",
  notifications: "settings.search.words.notifications",
  debrid: "settings.search.words.debrid",
  providers: "settings.search.words.providers",
  webdav: "settings.search.words.webdav",
  "arr.queue_management": "settings.search.words.clear_stuck",
  "auth.mode": "settings.search.words.sign_in_mode",
  "auth.oidc.client_id": "settings.search.words.sso_field",
  "auth.oidc.client_secret": "settings.search.words.sso_field",
  "auth.oidc.display_name": "settings.search.words.sso_field",
  "auth.oidc.issuer": "settings.search.words.sso",
  "auth.oidc.redirect_uri": "settings.search.words.sso_field",
  "auth.oidc.scopes": "settings.search.words.sso_field",
  "auth.oidc.username_claim": "settings.search.words.sso_field",
  "backup-database": "settings.search.words.backup_database",
  "backup-list": "settings.search.words.backup_list",
  "compact-database": "settings.search.words.compact_database",
  "database-move": "settings.search.words.database_move",
  "health.auto_repair": "settings.search.words.auto_repair",
  "health.check_percent": "settings.search.words.health_sample",
  "health.enabled": "settings.search.words.routine_checks",
  "health.par2_repair": "settings.search.words.par2_repair",
  "imports.library_dirs": "settings.search.words.library_dirs",
  "maintenance.backup.keep": "settings.search.words.backup_keep",
  "maintenance.window.start": "settings.search.words.daily_window",
  "metrics.prometheus": "settings.search.words.prometheus",
  "mount.dir": "settings.search.words.mount_dir",
  "mount.epoch_times": "settings.search.words.timestamps",
  "network.download_limit_mb_per_s": "settings.search.words.download_limit",
  "network.provider_proxy.enabled": "settings.search.words.provider_proxy",
  "network.public_url": "settings.search.words.public_url",
  "network.trusted_proxies": "settings.search.words.trusted_proxies",
  password: "settings.search.words.password",
  "performance.disk_cache_enabled": "settings.search.words.disk_cache",
  "performance.memory_cache_mb": "settings.search.words.memory_cache",
  "performance.read_ahead_mb": "settings.search.words.read_ahead",
  "queue.concurrency": "settings.search.words.concurrency",
  "queue.extra_blocklist": "settings.search.words.blocked_files",
  "queue.history_retention_days": "settings.search.words.history",
  "queue.nzb_retention_days": "settings.search.words.nzb_retention",
  "queue.nzb_user_agent": "settings.search.words.nzb_user_agent",
  "rclone_rc.enabled": "settings.search.words.rclone",
  "remove-dead-links": "settings.search.words.remove_dead_links",
  "remove-unlinked": "settings.search.words.remove_unlinked",
  "remove-unread-downloads": "settings.search.words.remove_unread",
  "sab.api_key": "settings.search.words.sab_key",
  "update.check": "settings.search.words.update_check",
  "webdav.client_delete": "settings.search.words.client_delete",
} satisfies Partial<Record<RowKey | Slug, MessageKey>>;

const isRow = (row: Row | string | null): row is Row => typeof row === "object" && row !== null;

/** Every row that has a place on a page, for the check that follows them all. */
export const settingRows = Object.values(rows).filter(isRow);

export const experimentId = (name: string) => `experiment-${name}`;

/** Where a link to `id` on this page may go, first choice first. None when `id` is not a setting. */
export function linkPlaces(category: Slug | undefined, id: string): string[] {
  if (category === "experiments" && id.startsWith(experimentId(""))) return [id];
  const row = settingRows.find((r) => r.category === category && r.id === id);
  return row ? [row.id, ...(row.under ? [row.under] : [])] : [];
}

/** Text to show. The server's own text is English in every language. */
export interface Shown {
  text: string;
  lang?: "en";
}

export interface Entry {
  key: string;
  category: Slug;
  /** The element the link focuses. Without one it goes to the title of the category. */
  id?: string;
  label: Shown;
  /** Where it is, from the outside in: the category, then the panel. */
  place: Shown[];
  /** The text to search, in the form `fold` gives. */
  labels: string[];
  words: string[];
  rest: string[];
  /** The same text sentence by sentence, for `reason`. Not the search words, which no page shows. */
  sentences: Sentence[];
}

export interface Sentence extends Shown {
  folded: string;
  /** The sheet it is in. */
  within?: Shown;
}

/** The text of a message as the catalog has it, with its tags and placeholders. */
export type ReadMessage = (key: MessageKey) => string;

/** Text in the form the search compares: no accents, capitals or hyphens. */
const fold = (text: string) =>
  text.normalize("NFD").replace(/\p{M}/gu, "").replaceAll("’", "'").replaceAll("-", " ").toLowerCase().replaceAll("ß", "ss");

/** A message in that form, without its tags and placeholders. */
const plain = (message: string) => fold(message.replace(/<[^>]*>|\{\{[^}]*\}\}/g, " "));

/** The sentences of a message that read well alone: a placeholder has no value here. */
const sentencesOf = (message: string) =>
  message
    .replace(/<[^>]*>/g, "")
    .split(/(?<=[.!?])\s+/)
    .filter((sentence) => sentence && !sentence.includes("{{"));

/**
 * Whether the server lists the job that needs the experiment. The settings tell that too, except while a restart is due:
 * it may be for this experiment or for something else.
 */
const recoveryJobShows = (view: View, jobs?: Job[]) =>
  jobs?.includes("fetch-recovery-data") ??
  (view.env_experiments.includes(BUCKET_EXPERIMENT) || (view.settings.experiments.includes(BUCKET_EXPERIMENT) && !view.restart_required));

/**
 * Everything the search finds, in the order of the pages. `languages` reads a message in the language shown, then in
 * English, so a word without a translation still finds its setting. `jobs` are the ones the server lists now, for when a
 * restart is due.
 */
export function entries(view: View, languages: [shown: ReadMessage, english: ReadMessage], jobs?: Job[]): Entry[] {
  const [shown, english] = languages;
  // A result shows the sheet before the sentence, so the words of both count.
  const say = (language: ReadMessage, keys: MessageKey[], sheet = "", lang?: "en"): Sentence[] => {
    const [within, before] = [placeOf(sheet), placeOf(sheet, language)?.text ?? ""];
    return keys.flatMap((key) => sentencesOf(language(key)).map((text) => ({ text, folded: fold(`${before} ${text}`), within, lang })));
  };
  // The language shown first, so an English sentence is only the reason for a word no other text has.
  const sentences = (keys: MessageKey[], sheet?: Slug) => [...say(shown, keys, sheet), ...say(english, keys, sheet, "en")];
  const read = (keys: MessageKey[]) => [...new Set(keys.flatMap((key) => languages.map((language) => plain(language(key)))))];
  // Read as `t(table[id])` with a plain string, the form in which `npm run i18n` sees that a message is in use.
  const wordsOf = (id: string) => languages.flatMap((t) => (searchWords[id] ? [plain(t(searchWords[id]))] : []));
  const placeOf = (slug: string, t = shown): Shown | undefined => (sheetPlaces[slug] ? { text: t(sheetPlaces[slug]) } : undefined);
  const experiments = view.experiments.map(
    (e): Entry => ({
      key: experimentId(e.name),
      category: "experiments",
      id: experimentId(e.name),
      label: { text: e.title, lang: "en" },
      place: [{ text: shown(categoryTitles.experiments) }],
      labels: [fold(e.title)],
      words: [fold(e.name)],
      rest: [fold(e.description), ...read([categoryTitles.experiments])],
      sentences: [
        ...sentencesOf(e.description).map((text): Sentence => ({ text, folded: fold(text), lang: "en" })),
        ...sentences([categoryTitles.experiments]),
      ],
    }),
  );
  const experiment = experiments.find((e) => e.id === experimentId(BUCKET_EXPERIMENT));
  const all = Object.entries(rows) as [RowKey, Row | string | null][];
  /** The paths of the settings that are found as `key`. */
  const foundAs = (key: string) => all.flatMap(([path, row]) => (row === key ? [path] : []));

  const toEntry = (key: RowKey, row: Row): Entry[] => {
    // The first panel of a category may have its name.
    const place = [...new Set([shown(categoryTitles[row.category]), ...(row.panel ? [shown(row.panel)] : [])])];
    // The place shows these in one language, or not at all when it leads to an experiment.
    const around = [categoryTitles[row.category], ...(row.panel ? [row.panel] : [])];
    const entry: Entry = {
      key,
      category: row.category,
      id: row.id,
      label: { text: shown(row.label) },
      place: place.map((text) => ({ text })),
      labels: read([row.label]),
      // Only a setting has a path. Jobs and other controls have no dot in their key.
      words: [...wordsOf(key), ...(key.includes(".") ? [key] : []), ...foundAs(key)],
      rest: read([...around, ...(row.match ?? [])]),
      sentences: sentences([row.label, ...(row.match ?? []), ...around]),
    };
    if (row.bucket && !experiment) return [];
    const shows = row.bucket === "settings" ? bucketVisibility(view) === "settings" : recoveryJobShows(view, jobs);
    if (!experiment || !row.bucket || shows) return [entry];
    // Its control does not exist until the experiment runs, so the link goes to the switch of the experiment.
    const { id, label, labels } = experiment;
    const rest = [...entry.rest, ...read([categoryTitles.experiments]), ...labels];
    const said = [...entry.sentences, ...sentences([categoryTitles.experiments])];
    return [{ ...entry, category: "experiments", id, place: [...experiment.place, label], rest, sentences: said }];
  };
  const settings = all.flatMap(([key, row]) => (isRow(row) ? toEntry(key, row) : []));

  return categories.flatMap(({ slug, group }): Entry[] => {
    const { names, hints = [] }: Holds = pageMatches[slug] ?? { names: [] };
    const sheet: Holds = sheetMatches[slug] ?? { names: [] };
    return [
      {
        key: slug,
        category: slug,
        label: { text: shown(categoryTitles[slug]) },
        place: [{ text: shown(groupLabels[group]) }],
        labels: read([categoryTitles[slug]]),
        words: [...wordsOf(slug), ...foundAs(slug), ...read([...names, ...sheet.names])],
        rest: read([groupLabels[group], categoryDescriptions[slug], ...hints, ...(sheet.hints ?? [])]),
        sentences: [
          ...sentences([categoryTitles[slug], ...names]),
          ...sentences([...sheet.names, ...(sheet.hints ?? [])], slug),
          ...sentences([categoryDescriptions[slug], ...hints, groupLabels[group]]),
        ],
      },
      ...(slug === "experiments" ? experiments : []),
      ...settings.filter((entry) => entry.category === slug),
    ];
  });
}

/** Whether a word of `text` starts with `word`. */
function startsWord(text: string, word: string): boolean {
  for (let at = text.indexOf(word); at !== -1; at = text.indexOf(word, at + 1)) {
    if (!/[\p{L}\p{N}]/u.test(text[at - 1] ?? "")) return true;
  }
  return false;
}

const NO_MATCH = 6;

/**
 * How well a typed word fits; lower is better. A match inside a word comes late, or "port" would find every import
 * first, but it counts: it is how a part of a German compound finds the whole. In a label it comes before a hint, or
 * "Speicher" would find what mentions storage before the "Arbeitsspeicher-Cache".
 */
function rank({ labels, words, rest }: Entry, word: string): number {
  if (labels.some((label) => label.startsWith(word))) return 0;
  if (labels.some((label) => startsWord(label, word))) return 1;
  if (words.some((text) => startsWord(text, word))) return 2;
  if (labels.some((label) => label.includes(word))) return 3;
  if (rest.some((text) => startsWord(text, word))) return 4;
  if ([...words, ...rest].some((text) => text.includes(word))) return 5;
  return NO_MATCH;
}

const wordsIn = (typed: string) => fold(typed).split(/\s+/).filter(Boolean);

/**
 * The entries that have every typed word, best first. The worst word decides. A category comes before the settings that
 * fit as well, and after that the order of the pages breaks ties.
 */
export function search(all: Entry[], typed: string): Entry[] {
  const words = wordsIn(typed);
  if (words.length === 0) return all;
  return all
    .map((entry) => ({ entry, rank: words.reduce((worst, word) => (worst === NO_MATCH ? worst : Math.max(worst, rank(entry, word))), 0) }))
    .filter((found) => found.rank < NO_MATCH)
    .sort((a, b) => a.rank - b.rank || Number(!!a.entry.id) - Number(!!b.entry.id))
    .map((found) => found.entry);
}

/**
 * The sentence that says why `entry` was found, for the typed words that its label and place do not show. None when
 * they show all of them, or when only a search word or the path of the setting has the rest.
 */
export function reason({ label, labels, place, sentences }: Entry, typed: string): Sentence | undefined {
  const shown = [label, ...place].map(({ text }) => fold(text));
  const absent = [...new Set(wordsIn(typed))].filter((word) => !shown.some((text) => text.includes(word)));
  // "preset balanced" on a translated page is about "Balanced": the English label has the other word.
  const others = absent.filter((word) => !labels.some((text) => text.includes(word)));
  const lacking = others.length > 0 ? others : absent;
  let best: Sentence | undefined;
  let most = 0;
  for (const sentence of sentences) {
    const fit = lacking.reduce((sum, word) => sum + (startsWord(sentence.folded, word) ? 2 : sentence.folded.includes(word) ? 1 : 0), 0);
    if (fit > most) [best, most] = [sentence, fit];
  }
  return best;
}
