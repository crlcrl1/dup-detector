use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::schemars::JsonSchema;
use rmcp::{Json, tool, tool_router};
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::config::Config;
use crate::index::{SourceIndex, parse_file};
use crate::language::LanguageId;
use crate::model::{CloneGroup, CloneType, SourceFile};

#[derive(Clone)]
pub struct CloneServer {
    state: Arc<ServerState>,
}

const MAX_CACHED_INDEXES: usize = 4;
const MAX_CACHED_INDEX_BYTES: usize = 512 * 1024 * 1024;
const IDLE_INDEX_TTL: Duration = Duration::from_secs(5 * 60);
const REAPER_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct IndexKey {
    workspace: PathBuf,
    scope: PathBuf,
}

struct CachedIndex {
    index: Arc<RwLock<SourceIndex>>,
    config_sources: Vec<(PathBuf, Option<SystemTime>)>,
    bytes: usize,
    last_used: Instant,
}

struct ServerState {
    default_config: Config,
    user_config: Option<PathBuf>,
    max_cached_indexes: usize,
    max_cached_bytes: usize,
    idle_ttl: Duration,
    on_reclaim: Option<fn()>,
    indexes: Mutex<HashMap<IndexKey, CachedIndex>>,
    build_locks: Mutex<HashMap<IndexKey, Weak<Mutex<()>>>>,
}

fn reclaim_memory(state: &ServerState) {
    if let Some(reclaim) = state.on_reclaim {
        reclaim();
    }
}

struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl CancelOnDrop {
    fn new() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (
            Self {
                flag: flag.clone(),
                armed: true,
            },
            flag,
        )
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Relaxed);
        }
    }
}

fn load_config(state: &ServerState, root: &Path) -> Result<Config, String> {
    Ok(Config::load_layered(root, state.user_config.as_deref())
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| state.default_config.clone()))
}

fn config_stamps(state: &ServerState, root: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    Config::source_stamps_layered(root, state.user_config.as_deref())
}

fn resolve_workspace(workspace: &str) -> Result<PathBuf, String> {
    let path = Path::new(workspace);
    if !path.is_absolute() {
        return Err(format!(
            "workspace `{workspace}` must be an absolute path to the agent's current working directory, not a relative path"
        ));
    }
    let root = dunce::canonicalize(path)
        .map_err(|e| format!("cannot resolve workspace `{workspace}`: {e}"))?;
    if !root.is_dir() {
        return Err(format!("workspace `{}` is not a directory", root.display()));
    }
    if cache::is_workspace_prohibited(&root) {
        return Err(format!(
            "workspace `{}` is not allowed: pass the agent's project working directory instead of `$HOME`, `/`, or a system/daemon directory",
            root.display()
        ));
    }
    Ok(root)
}

fn resolve_scope(workspace: &Path, scope: Option<&str>) -> Result<PathBuf, String> {
    let Some(scope) = scope else {
        return Ok(workspace.to_path_buf());
    };
    let path = Path::new(scope);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let root = dunce::canonicalize(&candidate)
        .map_err(|e| format!("cannot resolve scope `{scope}`: {e}"))?;
    if !root.is_dir() {
        return Err(format!("scope `{}` is not a directory", root.display()));
    }
    if !root.starts_with(workspace) {
        return Err(format!(
            "scope `{}` is outside workspace `{}`; only `workspace` and its subdirectories can be scanned",
            root.display(),
            workspace.display()
        ));
    }
    Ok(root)
}

fn build_index(
    workspace: &Path,
    scope: &Path,
    config: &Config,
    cancelled: &AtomicBool,
) -> Result<SourceIndex, String> {
    let cache_dir = cache::dir_for(workspace, config.cache_location);
    if cache_dir.is_some() && scope != workspace {
        let _ = cache::clear(&cache::dir_in(scope));
    }
    SourceIndex::build_with_cache_base_cancellable(
        scope,
        config,
        cache_dir.as_deref(),
        workspace,
        Some(cancelled),
    )
    .map_err(|e| format!("failed to index: {e}"))
}

fn evict_expired(
    indexes: &mut HashMap<IndexKey, CachedIndex>,
    idle_ttl: Duration,
    now: Instant,
) -> Vec<CachedIndex> {
    let expired: Vec<IndexKey> = indexes
        .iter()
        .filter(|(_, cached)| now.saturating_duration_since(cached.last_used) >= idle_ttl)
        .map(|(key, _)| key.clone())
        .collect();
    expired
        .into_iter()
        .filter_map(|key| indexes.remove(&key))
        .collect()
}

fn evict_for_budget(
    indexes: &mut HashMap<IndexKey, CachedIndex>,
    max_indexes: usize,
    max_bytes: usize,
    keep: Option<&IndexKey>,
) -> Vec<CachedIndex> {
    let mut evicted = Vec::new();
    let mut total_bytes: usize = indexes.values().map(|cached| cached.bytes).sum();
    while (indexes.len() > max_indexes || total_bytes > max_bytes)
        && let Some(oldest) = indexes
            .iter()
            .filter(|(key, _)| keep != Some(*key))
            .min_by_key(|(_, cached)| cached.last_used)
            .map(|(key, _)| key.clone())
    {
        if let Some(removed) = indexes.remove(&oldest) {
            total_bytes = total_bytes.saturating_sub(removed.bytes);
            evicted.push(removed);
        }
    }
    evicted
}

fn reap_expired_in(state: &ServerState, now: Instant) -> usize {
    let evicted = {
        let Ok(mut indexes) = state.indexes.lock() else {
            return 0;
        };
        evict_expired(&mut indexes, state.idle_ttl, now)
    };
    let count = evicted.len();
    drop(evicted);
    if count > 0 {
        reclaim_memory(state);
    }
    count
}

fn build_lock_for(state: &ServerState, key: &IndexKey) -> Result<Arc<Mutex<()>>, String> {
    let mut locks = state
        .build_locks
        .lock()
        .map_err(|_| "build lock map poisoned".to_string())?;
    locks.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
        return Ok(existing);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key.clone(), Arc::downgrade(&lock));
    Ok(lock)
}

fn lookup_cached(
    state: &ServerState,
    key: &IndexKey,
    now: Instant,
) -> Result<Option<Arc<RwLock<SourceIndex>>>, String> {
    let mut dropped = Vec::new();
    let hit = {
        let mut indexes = state
            .indexes
            .lock()
            .map_err(|_| "index lock poisoned".to_string())?;
        dropped.extend(evict_expired(&mut indexes, state.idle_ttl, now));
        let stale_config = indexes
            .get(key)
            .is_some_and(|cached| config_stamps(state, &key.scope) != cached.config_sources);
        if stale_config {
            if let Some(removed) = indexes.remove(key) {
                dropped.push(removed);
            }
            None
        } else if let Some(cached) = indexes.get_mut(key) {
            cached.last_used = now;
            Some(cached.index.clone())
        } else {
            None
        }
    };
    let dropped_any = !dropped.is_empty();
    drop(dropped);
    if dropped_any {
        reclaim_memory(state);
    }
    Ok(hit)
}

fn update_cached_bytes(
    state: &ServerState,
    key: &IndexKey,
    holder: &Arc<RwLock<SourceIndex>>,
    bytes: usize,
) {
    let mut dropped = Vec::new();
    if let Ok(mut indexes) = state.indexes.lock() {
        let same_entry = indexes
            .get(key)
            .is_some_and(|cached| Arc::ptr_eq(&cached.index, holder));
        if same_entry {
            if bytes > state.max_cached_bytes || state.max_cached_indexes == 0 {
                if let Some(removed) = indexes.remove(key) {
                    dropped.push(removed);
                }
            } else if let Some(cached) = indexes.get_mut(key) {
                cached.bytes = bytes;
                cached.last_used = Instant::now();
                dropped.extend(evict_for_budget(
                    &mut indexes,
                    state.max_cached_indexes,
                    state.max_cached_bytes,
                    Some(key),
                ));
            }
        }
    }
    let dropped_any = !dropped.is_empty();
    drop(dropped);
    if dropped_any {
        reclaim_memory(state);
    }
}

fn run_with_index<T, F>(
    state: &ServerState,
    workspace: &str,
    scope: Option<&str>,
    cancelled: &AtomicBool,
    f: F,
) -> Result<T, String>
where
    F: FnOnce(&SourceIndex, &Config) -> T,
{
    let workspace = resolve_workspace(workspace)?;
    let scope = resolve_scope(&workspace, scope)?;
    let key = IndexKey { workspace, scope };
    let now = Instant::now();

    let (holder, from_cache, retained) = match lookup_cached(state, &key, now)? {
        Some(holder) => (holder, true, true),
        None => {
            let build_lock = build_lock_for(state, &key)?;
            let _build_guard = build_lock
                .lock()
                .map_err(|_| "build lock poisoned".to_string())?;
            if let Some(holder) = lookup_cached(state, &key, Instant::now())? {
                (holder, true, true)
            } else {
                if cancelled.load(Ordering::Relaxed) {
                    return Err("request cancelled".to_string());
                }
                let config = load_config(state, &key.scope)?;
                let config_sources = config_stamps(state, &key.scope);
                let index = build_index(&key.workspace, &key.scope, &config, cancelled)?;
                if cancelled.load(Ordering::Relaxed) {
                    return Err("request cancelled".to_string());
                }
                let bytes = index.estimated_bytes();
                let holder = Arc::new(RwLock::new(index));
                let retained = bytes <= state.max_cached_bytes && state.max_cached_indexes > 0;
                if retained {
                    let evicted = {
                        let mut indexes = state
                            .indexes
                            .lock()
                            .map_err(|_| "index lock poisoned".to_string())?;
                        let mut evicted =
                            evict_expired(&mut indexes, state.idle_ttl, Instant::now());
                        indexes.insert(
                            key.clone(),
                            CachedIndex {
                                index: holder.clone(),
                                config_sources,
                                bytes,
                                last_used: Instant::now(),
                            },
                        );
                        evicted.extend(evict_for_budget(
                            &mut indexes,
                            state.max_cached_indexes,
                            state.max_cached_bytes,
                            Some(&key),
                        ));
                        evicted
                    };
                    let evicted_any = !evicted.is_empty();
                    drop(evicted);
                    if evicted_any {
                        reclaim_memory(state);
                    }
                }
                (holder, false, retained)
            }
        }
    };

    if from_cache {
        let mut index = holder
            .write()
            .map_err(|_| "index lock poisoned".to_string())?;
        index.refresh();
    }
    let (result, bytes) = {
        let index = holder
            .read()
            .map_err(|_| "index lock poisoned".to_string())?;
        let config = index.config().clone();
        let result = f(&index, &config);
        (result, index.estimated_bytes())
    };
    if retained {
        update_cached_bytes(state, &key, &holder, bytes);
    } else {
        drop(holder);
        reclaim_memory(state);
    }
    Ok(result)
}

fn reindex_workspace(state: &ServerState, workspace: &str) -> Result<(), String> {
    let workspace = resolve_workspace(workspace)?;
    let build_locks: Vec<Arc<Mutex<()>>> = {
        let mut locks = state
            .build_locks
            .lock()
            .map_err(|_| "build lock map poisoned".to_string())?;
        locks.retain(|_, weak| weak.strong_count() > 0);
        let mut matching: Vec<(IndexKey, Arc<Mutex<()>>)> = locks
            .iter()
            .filter(|(key, _)| key.workspace == workspace)
            .filter_map(|(key, weak)| Some((key.clone(), weak.upgrade()?)))
            .collect();
        matching.sort_by(|a, b| a.0.cmp(&b.0));
        matching.into_iter().map(|(_, lock)| lock).collect()
    };
    let mut guards = Vec::with_capacity(build_locks.len());
    for lock in &build_locks {
        guards.push(lock.lock().map_err(|_| "build lock poisoned".to_string())?);
    }
    let removed: Vec<CachedIndex> = {
        let mut indexes = state
            .indexes
            .lock()
            .map_err(|_| "index lock poisoned".to_string())?;
        let keys: Vec<IndexKey> = indexes
            .keys()
            .filter(|key| key.workspace == workspace)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| indexes.remove(&key))
            .collect()
    };
    let removed_any = !removed.is_empty();
    for cached in removed {
        drop(cached.index.write());
    }
    if removed_any {
        reclaim_memory(state);
    }
    if !cache::is_cache_prohibited(&workspace) {
        SourceIndex::clear_cache(&workspace);
    }
    drop(guards);
    Ok(())
}

impl CloneServer {
    pub fn new(default_config: Config) -> Self {
        Self::with_reclaim_hook(default_config, None)
    }

    pub fn with_reclaim_hook(default_config: Config, on_reclaim: Option<fn()>) -> Self {
        Self {
            state: Arc::new(ServerState {
                default_config,
                user_config: crate::config::user_config_path(),
                max_cached_indexes: MAX_CACHED_INDEXES,
                max_cached_bytes: MAX_CACHED_INDEX_BYTES,
                idle_ttl: IDLE_INDEX_TTL,
                on_reclaim,
                indexes: Mutex::new(HashMap::new()),
                build_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn reap_expired(&self) -> usize {
        reap_expired_in(&self.state, Instant::now())
    }

    pub fn spawn_reaper(&self) -> tokio::task::JoinHandle<()> {
        let state = self.state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(REAPER_INTERVAL);
            interval.tick().await;
            loop {
                interval.tick().await;
                let evicted = reap_expired_in(&state, Instant::now());
                if evicted > 0 {
                    tracing::debug!(evicted, "evicted idle MCP indexes");
                }
            }
        })
    }

    async fn with_index<T, F>(
        &self,
        workspace: String,
        scope: Option<String>,
        f: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&SourceIndex, &Config) -> T + Send + 'static,
    {
        let state = self.state.clone();
        let (mut cancel_guard, cancelled) = CancelOnDrop::new();
        let result = tokio::task::spawn_blocking(move || {
            run_with_index(&state, &workspace, scope.as_deref(), &cancelled, f)
        })
        .await
        .map_err(|e| format!("scan task panicked: {e}"))?;
        cancel_guard.disarm();
        result
    }
}

// schemars tags `usize`/`u32` with non-standard `format` values (`uint`/`uint32`) that
// strict MCP schema validators reject as unknown. These emit a plain integer schema with
// no `format`; they only affect the generated JSON schema, not serde (de)serialization.
fn integer_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "integer"
    })
}

fn nullable_integer_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"]
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindClonesParams {
    /// Absolute path to the agent's current working directory (workspace root). Must be the agent's working directory itself, NOT a subdirectory — use `scope` to narrow a scan to a subdirectory. Anchors the on-disk token cache and rejects `$HOME`, `/`, or system/daemon directories.
    pub workspace: String,
    /// Optional subdirectory inside `workspace` to scan (relative to `workspace` or absolute); defaults to `workspace`. Paths outside `workspace` are rejected, and the cache always stays at `workspace`.
    pub scope: Option<String>,
    /// Minimum number of lines for a clone group (default 7).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub min_lines: Option<usize>,
    /// Minimum number of occurrences per group (default 2).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub min_occurrences: Option<usize>,
    /// Maximum number of groups to return (default: no limit).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub max_groups: Option<usize>,
    /// Restrict results to these clone types: "type-1", "type-2".
    pub types: Option<Vec<CloneType>>,
    /// Allow consistent literal renames to match as clones.
    pub parameterize_literals: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindClonesInFileParams {
    /// Absolute path to the agent's current working directory (workspace root). Must be the agent's working directory itself, NOT a subdirectory — use `scope` to narrow a scan to a subdirectory. Anchors the on-disk token cache and rejects `$HOME`, `/`, or system/daemon directories.
    pub workspace: String,
    /// Path of the file to inspect, relative to `scope` or `workspace`, or absolute inside `scope`.
    pub file: String,
    /// Optional subdirectory inside `workspace` to scan (relative to `workspace` or absolute); defaults to `workspace`. Paths outside `workspace` are rejected, and the cache always stays at `workspace`.
    pub scope: Option<String>,
    /// Minimum number of lines for a clone group (default 7).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub min_lines: Option<usize>,
    /// Minimum number of occurrences per group (default 2).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub min_occurrences: Option<usize>,
    /// Maximum number of groups to return (default: no limit).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub max_groups: Option<usize>,
    /// Restrict results to these clone types: "type-1", "type-2".
    pub types: Option<Vec<CloneType>>,
    /// Allow consistent literal renames to match as clones.
    pub parameterize_literals: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindClonesForRegionParams {
    /// Absolute path to the agent's current working directory (workspace root). Must be the agent's working directory itself, NOT a subdirectory — use `scope` to narrow a scan to a subdirectory. Anchors the on-disk token cache and rejects `$HOME`, `/`, or system/daemon directories.
    pub workspace: String,
    /// Path of the file containing the region, relative to `scope` or `workspace`, or absolute inside `scope`.
    pub file: String,
    /// First line of the region (1-based, inclusive).
    #[schemars(schema_with = "integer_schema")]
    pub start_line: u32,
    /// Last line of the region (1-based, inclusive).
    #[schemars(schema_with = "integer_schema")]
    pub end_line: u32,
    /// Optional subdirectory inside `workspace` to scan (relative to `workspace` or absolute); defaults to `workspace`. Paths outside `workspace` are rejected, and the cache always stays at `workspace`.
    pub scope: Option<String>,
    /// Minimum number of lines for a clone group; defaults to min(config.min_lines, line span of the region).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub min_lines: Option<usize>,
    /// Maximum number of groups to return (default: no limit).
    #[schemars(schema_with = "nullable_integer_schema")]
    pub max_groups: Option<usize>,
    /// Restrict results to these clone types: "type-1", "type-2".
    pub types: Option<Vec<CloneType>>,
    /// Allow consistent literal renames to match as clones.
    pub parameterize_literals: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReindexParams {
    /// Absolute path to the agent's current working directory (workspace root). Must be the agent's working directory itself, NOT a subdirectory. Drops all in-memory indexes for this workspace and clears its on-disk cache.
    pub workspace: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ScanResponse {
    #[schemars(schema_with = "integer_schema")]
    pub files_scanned: usize,
    pub groups: Vec<CloneGroupDto>,
}

impl ScanResponse {
    pub fn from_groups(index: &SourceIndex, groups: Vec<CloneGroup>) -> Self {
        let files: Vec<&SourceFile> = index.files().iter().collect();
        Self::from_files(&files, groups)
    }

    pub fn from_files(files: &[&SourceFile], groups: Vec<CloneGroup>) -> Self {
        Self {
            files_scanned: files.len(),
            groups: groups.iter().map(|g| to_dto(files, g)).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CloneGroupDto {
    #[schemars(schema_with = "integer_schema")]
    pub token_count: usize,
    pub clone_type: CloneType,
    pub occurrences: Vec<OccurrenceDto>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OccurrenceDto {
    pub path: String,
    #[schemars(schema_with = "integer_schema")]
    pub start_line: u32,
    #[schemars(schema_with = "integer_schema")]
    pub end_line: u32,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReindexResponse {
    pub ok: bool,
}

fn to_dto(files: &[&SourceFile], group: &CloneGroup) -> CloneGroupDto {
    let occurrences = group
        .occurrences
        .iter()
        .map(|occ| {
            let file = files[occ.file as usize];
            let start_line = file.token_line(occ.start as usize);
            let end_line = file.token_end_line((occ.end - 1) as usize);
            OccurrenceDto {
                path: file.path.display().to_string(),
                start_line,
                end_line,
            }
        })
        .collect();
    CloneGroupDto {
        token_count: group.token_count,
        clone_type: group.clone_type,
        occurrences,
    }
}

fn resolve_file(workspace: &Path, scope: &Path, file: &str) -> Option<PathBuf> {
    let path = Path::new(file);
    if path.is_absolute() {
        let absolute = dunce::canonicalize(path).ok()?;
        return absolute.starts_with(scope).then_some(absolute);
    }
    for base in [scope, workspace] {
        if let Ok(absolute) = dunce::canonicalize(base.join(path))
            && absolute.starts_with(scope)
        {
            return Some(absolute);
        }
    }
    None
}

fn token_span_for_lines(
    file: &SourceFile,
    start_line: u32,
    end_line: u32,
) -> Option<(usize, usize)> {
    let tokens = &file.tokens;
    let first = file.line_offset(start_line);
    let limit = if end_line == u32::MAX {
        usize::MAX
    } else {
        file.line_offset(end_line + 1)
    };
    let start = tokens.partition_point(|t| (t.start as usize) < first);
    let end = tokens.partition_point(|t| (t.start as usize) < limit);
    (start < end).then_some((start, end))
}

fn find_clones_in_index(
    index: &SourceIndex,
    config: &Config,
    params: FindClonesParams,
) -> Result<ScanResponse, String> {
    let mut cfg = config
        .clone()
        .with_limits(params.min_lines, params.min_occurrences, params.max_groups)
        .map_err(|e| e.to_string())?;
    if let Some(v) = params.parameterize_literals {
        cfg.parameterize_literals = v;
    }
    cfg.types = params.types;
    let groups = index.find_clones(&cfg);
    Ok(ScanResponse::from_groups(index, groups))
}

fn resolve_file_in_index(index: &SourceIndex, file: &str) -> Result<PathBuf, String> {
    resolve_file(index.cache_base(), index.root(), file).ok_or_else(|| {
        format!(
            "cannot resolve file `{file}` under `{}`",
            index.root().display()
        )
    })
}

fn find_clones_in_file_from_index(
    index: &SourceIndex,
    config: &Config,
    params: FindClonesInFileParams,
) -> Result<ScanResponse, String> {
    let resolved = resolve_file_in_index(index, &params.file)?;
    let file_index = index.file_by_path(&resolved).ok_or_else(|| {
        format!(
            "`{}` is not a supported source file in the project",
            params.file
        )
    })?;
    let mut cfg = config
        .clone()
        .with_limits(params.min_lines, params.min_occurrences, params.max_groups)
        .map_err(|e| e.to_string())?;
    if let Some(v) = params.parameterize_literals {
        cfg.parameterize_literals = v;
    }
    cfg.types = params.types;
    let files: Vec<&SourceFile> = index.files().iter().collect();
    let token_count = files[file_index].tokens.len();
    let groups = crate::detect::detect_in_spans(&files, &[(file_index, 0, token_count)], &cfg);
    Ok(ScanResponse::from_files(&files, groups))
}

fn find_clones_for_region_in_index(
    index: &SourceIndex,
    config: &Config,
    params: FindClonesForRegionParams,
) -> Result<ScanResponse, String> {
    if params.start_line == 0 {
        return Err("`start_line` is 1-based and must be at least 1".to_string());
    }
    if params.end_line < params.start_line {
        return Err(format!(
            "`end_line` ({}) must be >= `start_line` ({})",
            params.end_line, params.start_line
        ));
    }
    let resolved = resolve_file_in_index(index, &params.file)?;
    let parsed;
    let files: Vec<&SourceFile>;
    let (file, file_idx) = if let Some(i) = index.file_by_path(&resolved) {
        files = index.files().iter().collect();
        (files[i], i)
    } else {
        let language = LanguageId::from_path(&resolved)
            .ok_or_else(|| format!("unsupported file type: `{}`", params.file))?;
        if !config.language_enabled(language) {
            return Err(format!(
                "language `{language}` is disabled by configuration"
            ));
        }
        parsed = parse_file(&resolved, language, config.max_file_bytes)
            .ok_or_else(|| format!("cannot read or parse `{}`", params.file))?;
        files = index
            .files()
            .iter()
            .chain(std::iter::once(&parsed))
            .collect();
        let idx = files.len() - 1;
        (files[idx], idx)
    };
    let Some((span_start, span_end)) =
        token_span_for_lines(file, params.start_line, params.end_line)
    else {
        return Ok(ScanResponse {
            files_scanned: files.len(),
            groups: Vec::new(),
        });
    };
    let region_lines = file.code_lines_in_range(span_start, span_end);
    let min_lines = params
        .min_lines
        .unwrap_or(config.min_lines.min(region_lines));
    let mut cfg = config
        .clone()
        .with_limits(Some(min_lines), None, params.max_groups)
        .map_err(|e| e.to_string())?;
    if let Some(v) = params.parameterize_literals {
        cfg.parameterize_literals = v;
    }
    cfg.types = params.types;
    let groups = crate::detect::detect_in_spans(&files, &[(file_idx, span_start, span_end)], &cfg);
    Ok(ScanResponse::from_files(&files, groups))
}

#[tool_router(server_handler)]
impl CloneServer {
    #[tool(
        description = "Find duplicated code across `workspace` (or a subdirectory via `scope`). `workspace` is required and MUST be the agent's current working directory, NOT a subdirectory; pass `scope` to narrow a scan to a subdirectory while keeping the token cache anchored at `workspace`. Returns clone groups sorted by size; token-efficient (no source excerpts)."
    )]
    async fn find_clones(
        &self,
        Parameters(params): Parameters<FindClonesParams>,
    ) -> Result<Json<ScanResponse>, String> {
        let workspace = params.workspace.clone();
        let scope = params.scope.clone();
        let response = self
            .with_index(workspace, scope, move |index, config| {
                find_clones_in_index(index, config, params)
            })
            .await?;
        Ok(Json(response?))
    }

    #[tool(
        description = "Find clones that involve a specific file. `workspace` is required and MUST be the agent's current working directory, NOT a subdirectory; pass `scope` to narrow scanning to a subdirectory while keeping the cache at `workspace`. `file` may be relative to `scope` or `workspace`, or absolute inside `scope`."
    )]
    async fn find_clones_in_file(
        &self,
        Parameters(params): Parameters<FindClonesInFileParams>,
    ) -> Result<Json<ScanResponse>, String> {
        let workspace = params.workspace.clone();
        let scope = params.scope.clone();
        let response = self
            .with_index(workspace, scope, move |index, config| {
                find_clones_in_file_from_index(index, config, params)
            })
            .await?;
        Ok(Json(response?))
    }

    #[tool(
        description = "Check whether the code in `file` between `start_line` and `end_line` (1-based, inclusive) is duplicated elsewhere in `workspace` (or `scope`). `workspace` is required and MUST be the agent's current working directory, NOT a subdirectory; pass `scope` to narrow scanning while keeping the cache at `workspace`. If the file is not part of the index yet (e.g. newly created), it is parsed on the fly."
    )]
    async fn find_clones_for_region(
        &self,
        Parameters(params): Parameters<FindClonesForRegionParams>,
    ) -> Result<Json<ScanResponse>, String> {
        let workspace = params.workspace.clone();
        let scope = params.scope.clone();
        let response = self
            .with_index(workspace, scope, move |index, config| {
                find_clones_for_region_in_index(index, config, params)
            })
            .await?;
        Ok(Json(response?))
    }

    #[tool(
        description = "Drop all in-memory indexes for `workspace` and clear its on-disk token cache. `workspace` is required and MUST be the agent's current working directory, NOT a subdirectory. The next scan re-indexes from scratch."
    )]
    async fn reindex(
        &self,
        Parameters(params): Parameters<ReindexParams>,
    ) -> Result<Json<ReindexResponse>, String> {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            reindex_workspace(&state, &params.workspace)?;
            Ok(Json(ReindexResponse { ok: true }))
        })
        .await
        .map_err(|e| format!("reindex task panicked: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dup-detector-server-{name}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_state() -> ServerState {
        ServerState {
            default_config: Config::default(),
            user_config: None,
            max_cached_indexes: MAX_CACHED_INDEXES,
            max_cached_bytes: MAX_CACHED_INDEX_BYTES,
            idle_ttl: IDLE_INDEX_TTL,
            on_reclaim: None,
            indexes: Mutex::new(HashMap::new()),
            build_locks: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn workspace_rejects_relative_home_root_and_daemon_dirs() {
        let state = test_state();
        let cancelled = AtomicBool::new(false);

        let relative = run_with_index(&state, ".", None, &cancelled, |_, _| ());
        assert!(relative.unwrap_err().contains("must be an absolute path"));

        let fs_root = run_with_index(&state, "/", None, &cancelled, |_, _| ());
        assert!(fs_root.unwrap_err().contains("not allowed"));

        if let Some(home) = dirs::home_dir() {
            let err = run_with_index(&state, home.to_str().unwrap(), None, &cancelled, |_, _| ())
                .unwrap_err();
            assert!(err.contains("not allowed"));
        }

        let parent = temp_dir("daemon-reject");
        let daemon = parent.join("daemon-cwd");
        fs::create_dir_all(&daemon).unwrap();
        let err = run_with_index(
            &state,
            daemon.to_str().unwrap(),
            None,
            &cancelled,
            |_, _| (),
        )
        .unwrap_err();
        assert!(err.contains("not allowed"));
        assert!(!daemon.join(".dup-detector").exists());
        fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn scope_outside_workspace_is_rejected() {
        let workspace = temp_dir("scope-reject-ws");
        let elsewhere = temp_dir("scope-reject-out");
        let state = test_state();
        let cancelled = AtomicBool::new(false);
        let result = run_with_index(
            &state,
            workspace.to_str().unwrap(),
            Some(elsewhere.to_str().unwrap()),
            &cancelled,
            |_, _| (),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("outside workspace"));
        fs::remove_dir_all(&workspace).ok();
        fs::remove_dir_all(&elsewhere).ok();
    }

    #[test]
    fn subdir_scope_uses_workspace_cache_dir_and_resolves_files() {
        let workspace = temp_dir("scope-cache-ws");
        let sub = workspace.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let source = "fn f() {\n    let x = 1;\n    let y = 2;\n    let z = x + y;\n    println!(\"{z}\");\n}\n";
        fs::write(sub.join("a.rs"), source).unwrap();
        fs::write(sub.join("b.rs"), source).unwrap();
        fs::write(workspace.join("outside.rs"), source).unwrap();
        let state = test_state();
        let cancelled = AtomicBool::new(false);
        let entry_count = |dir: &Path| {
            fs::read_dir(dir)
                .map(|entries| entries.count())
                .unwrap_or(0)
        };

        let files = run_with_index(
            &state,
            workspace.to_str().unwrap(),
            Some("sub"),
            &cancelled,
            |index, _| {
                let ws = index.cache_base();
                let sc = index.root();
                assert!(resolve_file(ws, sc, "a.rs").is_some());
                assert!(resolve_file(ws, sc, "sub/a.rs").is_some());
                assert!(resolve_file(ws, sc, sub.join("a.rs").to_str().unwrap()).is_some());
                assert!(resolve_file(ws, sc, "outside.rs").is_none());
                index.files().len()
            },
        )
        .unwrap();
        assert_eq!(files, 2);
        assert!(workspace.join(".dup-detector").is_dir());
        assert!(!sub.join(".dup-detector").exists());
        let sub_count = entry_count(&workspace.join(".dup-detector"));
        assert_eq!(sub_count, 2);

        let files = run_with_index(
            &state,
            workspace.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| index.files().len(),
        )
        .unwrap();
        assert_eq!(files, 3);
        assert_eq!(entry_count(&workspace.join(".dup-detector")), 3);
        assert!(!sub.join(".dup-detector").exists());
        fs::remove_dir_all(&workspace).ok();
    }

    #[test]
    fn hidden_workspace_scans_without_creating_cache() {
        let parent = temp_dir("hidden-ws-parent");
        let hidden = parent.join(".hidden-ws");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(hidden.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();
        let state = test_state();
        let cancelled = AtomicBool::new(false);
        let files = run_with_index(
            &state,
            hidden.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| index.files().len(),
        )
        .unwrap();
        assert_eq!(files, 1);
        assert!(!hidden.join(".dup-detector").exists());
        let canonical = dunce::canonicalize(&hidden).unwrap();
        if let Some(user_dir) = cache::user_cache_dir(&canonical) {
            assert!(!user_dir.exists());
        }
        fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn reindex_clears_only_target_workspace() {
        let ws_a = temp_dir("reindex-ws-a");
        let ws_b = temp_dir("reindex-ws-b");
        fs::write(ws_a.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();
        fs::write(ws_b.join("b.rs"), "fn b() { let y = 2; }\n").unwrap();
        let state = test_state();
        let cancelled = AtomicBool::new(false);
        run_with_index(
            &state,
            ws_a.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| {
                assert_eq!(index.files().len(), 1);
            },
        )
        .unwrap();
        run_with_index(
            &state,
            ws_b.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| {
                assert_eq!(index.files().len(), 1);
            },
        )
        .unwrap();
        assert_eq!(state.indexes.lock().unwrap().len(), 2);
        assert!(ws_a.join(".dup-detector").is_dir());
        assert!(ws_b.join(".dup-detector").is_dir());

        reindex_workspace(&state, ws_a.to_str().unwrap()).unwrap();
        assert!(!ws_a.join(".dup-detector").exists());
        assert!(ws_b.join(".dup-detector").is_dir());
        assert_eq!(state.indexes.lock().unwrap().len(), 1);

        fs::remove_dir_all(&ws_a).ok();
        fs::remove_dir_all(&ws_b).ok();
    }

    #[test]
    fn idle_ttl_evicts_expired_indexes() {
        let ws = temp_dir("idle-ttl");
        fs::write(ws.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();
        let mut state = test_state();
        state.idle_ttl = Duration::from_millis(20);
        let cancelled = AtomicBool::new(false);
        run_with_index(&state, ws.to_str().unwrap(), None, &cancelled, |_, _| ()).unwrap();
        assert_eq!(state.indexes.lock().unwrap().len(), 1);

        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(reap_expired_in(&state, Instant::now()), 1);
        assert!(state.indexes.lock().unwrap().is_empty());
        fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn memory_budget_evicts_lru_and_drops_oversized_indexes() {
        let ws_a = temp_dir("budget-a");
        let ws_b = temp_dir("budget-b");
        fs::write(ws_a.join("a.rs"), "fn a() { let x = 1; let y = 2; }\n").unwrap();
        fs::write(ws_b.join("b.rs"), "fn b() { let x = 1; let y = 2; }\n").unwrap();
        let cancelled = AtomicBool::new(false);

        let mut tiny = test_state();
        tiny.max_cached_bytes = 1;
        let files = run_with_index(
            &tiny,
            ws_a.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| index.files().len(),
        )
        .unwrap();
        assert_eq!(files, 1);
        assert!(
            tiny.indexes.lock().unwrap().is_empty(),
            "oversized index must not stay cached in memory"
        );

        let mut single_fit = test_state();
        let measured = run_with_index(
            &single_fit,
            ws_a.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| index.estimated_bytes(),
        )
        .unwrap();
        single_fit.max_cached_bytes = measured + 64;
        run_with_index(
            &single_fit,
            ws_b.to_str().unwrap(),
            None,
            &cancelled,
            |index, _| assert_eq!(index.files().len(), 1),
        )
        .unwrap();
        assert_eq!(single_fit.indexes.lock().unwrap().len(), 1);
        let remaining = single_fit
            .indexes
            .lock()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .workspace
            .clone();
        assert_eq!(remaining, dunce::canonicalize(&ws_b).unwrap());

        fs::remove_dir_all(&ws_a).ok();
        fs::remove_dir_all(&ws_b).ok();
    }

    #[test]
    fn mcp_tool_schemas_require_workspace_root() {
        let tools = CloneServer::tool_router().list_all();
        assert_eq!(tools.len(), 4);
        for tool in tools {
            let desc = tool.description.as_deref().unwrap_or_default();
            assert!(
                desc.contains("workspace") && desc.contains("NOT a subdirectory"),
                "tool {} description should explain workspace rule: {desc}",
                tool.name
            );
            let required = tool
                .input_schema
                .get("required")
                .and_then(|v| v.as_array())
                .expect("required array");
            assert!(
                required
                    .iter()
                    .any(|item| item.as_str() == Some("workspace")),
                "tool {} must require `workspace`",
                tool.name
            );
            let ws_desc = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.get("workspace"))
                .and_then(|w| w.get("description"))
                .and_then(|d| d.as_str())
                .unwrap_or_default();
            assert!(
                ws_desc.contains("NOT a subdirectory"),
                "tool {} workspace param description must state NOT a subdirectory: {ws_desc}",
                tool.name
            );
        }
    }

    #[test]
    fn cancelled_request_does_not_cache_index() {
        let ws = temp_dir("cancelled-req");
        fs::write(ws.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();
        let state = test_state();
        let cancelled = AtomicBool::new(true);
        let result = run_with_index(&state, ws.to_str().unwrap(), None, &cancelled, |_, _| ());
        assert!(result.is_err());
        assert!(state.indexes.lock().unwrap().is_empty());
        assert!(!ws.join(".dup-detector").exists());
        fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn file_and_region_queries_support_literal_parameterization() {
        let workspace = temp_dir("literal-query-params");
        let source = r#"fn ensure_font_resource() -> Result<()> {
    let mut fonts = match resources.get(b"Font") {
        Ok(Object::Dictionary(fonts)) => fonts.clone(),
        Ok(Object::Reference(id)) => document.get_dictionary(*id)?.clone(),
        _ => Dictionary::new(),
    };
    Ok(())
}

fn ensure_xobject_resource() -> Result<()> {
    let mut xobjects = match resources.get(b"XObject") {
        Ok(Object::Dictionary(xobjects)) => xobjects.clone(),
        Ok(Object::Reference(id)) => document.get_dictionary(*id)?.clone(),
        _ => Dictionary::new(),
    };
    Ok(())
}
"#;
        fs::write(workspace.join("a.rs"), source).unwrap();
        let config = Config {
            min_lines: 5,
            ..Config::default()
        };
        let index = SourceIndex::build_with_cache(&workspace, &config, None).unwrap();
        let ws = workspace.to_str().unwrap().to_string();
        let region_params = |parameterize_literals| FindClonesForRegionParams {
            workspace: ws.clone(),
            file: "a.rs".to_string(),
            start_line: 2,
            end_line: 6,
            scope: None,
            min_lines: Some(5),
            max_groups: None,
            types: None,
            parameterize_literals,
        };
        let strict =
            find_clones_for_region_in_index(&index, &config, region_params(Some(false))).unwrap();
        assert!(strict.groups.is_empty());

        let parameterized =
            find_clones_for_region_in_index(&index, &config, region_params(None)).unwrap();
        assert!(parameterized.groups.iter().any(|group| {
            group
                .occurrences
                .iter()
                .any(|occurrence| occurrence.start_line <= 2 && occurrence.end_line >= 6)
                && group
                    .occurrences
                    .iter()
                    .any(|occurrence| occurrence.start_line <= 11 && occurrence.end_line >= 15)
        }));

        let file_params = |parameterize_literals| FindClonesInFileParams {
            workspace: ws.clone(),
            file: "a.rs".to_string(),
            scope: None,
            min_lines: Some(5),
            min_occurrences: None,
            max_groups: None,
            types: None,
            parameterize_literals,
        };
        let strict =
            find_clones_in_file_from_index(&index, &config, file_params(Some(false))).unwrap();
        assert!(strict.groups.is_empty());
        let file_response =
            find_clones_in_file_from_index(&index, &config, file_params(None)).unwrap();
        assert!(!file_response.groups.is_empty());
        fs::remove_dir_all(&workspace).ok();
    }
}
