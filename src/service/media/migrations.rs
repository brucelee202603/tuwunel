use std::{
	collections::HashSet,
	ffi::{OsStr, OsString},
	fs, io,
	path::{Path, PathBuf},
	sync::Arc,
	time::Instant,
};

use tuwunel_core::{
	Config, Result, debug, debug_info, debug_warn, error,
	error::inspect_debug_log,
	info,
	utils::{ReadyExt, stream::TryIgnore},
	warn,
};
use tuwunel_database::{Database, Map};

use crate::Services;

struct MediaStorage<'a> {
	database: &'a Arc<Database>,
	mediaid_file: &'a Arc<Map>,
	mediaid_user: &'a Arc<Map>,
}

/// Migrates a media directory from legacy base64 file names to sha2 file names.
/// All errors are fatal. Upon success the database is keyed to not perform this
/// again.
pub(crate) async fn migrate_sha256_media(services: &Services) -> Result {
	let db = &services.db;
	let config = &services.server.config;

	warn!("Migrating legacy base64 file names to sha256 file names");
	let mediaid_file = &db["mediaid_file"];

	// Move old media files to new names
	let mut changes = Vec::<(PathBuf, PathBuf)>::new();
	mediaid_file
		.raw_keys()
		.ignore_err()
		.ready_for_each(|key| {
			let old = services.media.get_media_path_b64(key);
			let new = services.media.get_media_path_sha256(key);
			debug!(?key, ?old, ?new, num = changes.len(), "change");
			changes.push((old, new));
		})
		.await;

	// move the file to the new location
	for (old_path, path) in changes {
		if old_path.exists() {
			tokio::fs::rename(&old_path, &path).await?;
			if config.media_compat_file_link {
				symlink_file(&path, &old_path).await?;
			}
		}
	}

	db["global"].insert(b"feat_sha256_media", []);
	info!("Finished applying sha256_media");
	Ok(())
}

/// Check is run on startup for prior-migrated media directories. This handles:
/// - Going back and forth to non-sha256 legacy binaries (e.g. upstream).
/// - Deletion of artifacts in the media directory which will then fall out of
///   sync with the database.
pub(crate) async fn checkup_sha256_media(services: &Services) -> Result {
	use crate::media::encode_key;

	debug!("Checking integrity of media directory");
	let db = &services.db;
	let media = &services.media;
	let config = &services.server.config;
	let mediaid_file = &db["mediaid_file"];
	let mediaid_user = &db["mediaid_user"];
	let storage = MediaStorage { database: db, mediaid_file, mediaid_user };
	let timer = Instant::now();

	let dir = media.get_media_dir();
	let files: HashSet<OsString> = fs::read_dir(dir)
		.inspect_err(inspect_debug_log)
		.into_iter()
		.flatten()
		.filter_map(|ent| ent.map_or(None, |ent| Some(ent.path().into_os_string())))
		.collect();

	for key in media.db.get_all_media_keys().await {
		let new_path = media.get_media_path_sha256(&key).into_os_string();
		let old_path = media.get_media_path_b64(&key).into_os_string();
		if let Err(e) =
			handle_media_check(&storage, config, &files, &key, &new_path, &old_path).await
		{
			error!(
				media_id = ?encode_key(&key), ?new_path, ?old_path,
				"Failed to resolve media check failure: {e}"
			);
		}
	}

	debug_info!(
		elapsed = ?timer.elapsed(),
		"Finished checking media directory"
	);

	Ok(())
}

async fn handle_media_check(
	storage: &MediaStorage<'_>,
	config: &Config,
	files: &HashSet<OsString>,
	key: &[u8],
	new_path: &OsStr,
	old_path: &OsStr,
) -> Result {
	use crate::media::encode_key;

	let new_exists = files.contains(new_path);
	let old_exists = files.contains(old_path);
	let old_is_symlink = async || {
		tokio::fs::symlink_metadata(old_path)
			.await
			.is_ok_and(|md| md.is_symlink())
	};

	if config.prune_missing_media && !old_exists && !new_exists {
		error!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Media is missing at all paths. Removing from database..."
		);

		let mut txn = storage.database.txn();

		txn.del_raw(storage.mediaid_file, key);
		txn.del_raw(storage.mediaid_user, key);
		txn.execute();
	}

	if config.media_compat_file_link && !old_exists && new_exists {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Media found but missing legacy link. Fixing..."
		);

		symlink_file(&new_path, &old_path).await?;
	}

	if config.media_compat_file_link && !new_exists && old_exists {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Legacy media found without sha256 migration. Fixing..."
		);

		debug_assert!(
			old_is_symlink().await,
			"Legacy media not expected to be a symlink without an existing sha256 migration."
		);

		tokio::fs::rename(&old_path, &new_path).await?;
		symlink_file(&new_path, &old_path).await?;
	}

	if !config.media_compat_file_link && old_exists && old_is_symlink().await {
		debug_warn!(
			media_id = ?encode_key(key), ?new_path, ?old_path,
			"Legacy link found but compat disabled. Cleansing symlink..."
		);

		debug_assert!(
			new_exists,
			"sha256 migration into new file expected prior to cleaning legacy symlink here."
		);

		tokio::fs::remove_file(&old_path).await?;
	}

	Ok(())
}

/// Links `link` to the file at `target`.
///
/// `tokio::fs::symlink` is unix-only. Windows distinguishes a link to a file
/// from a link to a directory and offers `symlink_file` for the former, which
/// is what every caller here wants. Elsewhere there is no portable equivalent
/// to call.
async fn symlink_file(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
	#[cfg(unix)]
	{
		tokio::fs::symlink(target, link).await
	}

	#[cfg(windows)]
	{
		tokio::fs::symlink_file(target, link).await
	}

	#[cfg(not(any(unix, windows)))]
	{
		_ = (target, link);

		Err(io::Error::new(
			io::ErrorKind::Unsupported,
			"Symlinks are not supported on this platform.",
		))
	}
}

/// Backfills `mediaid_local_last_access` and `mediaid_remote_last_access` for
/// existing media on upgrade.  Runs only once (guarded by the
/// "feat_media_last_access" marker key).
///
/// For each existing key in `mediaid_file` the mtime reported by the first
/// storage provider is used.  If no mtime is available the current timestamp
/// is used instead so the entry is not immediately eligible for retention
/// cleanup.
pub(crate) async fn backfill_media_last_access(services: &Services) -> Result {
	let db = &services.db;
	let media = &services.media;

	// Idempotency guard
	if db["global"].get("feat_media_last_access").await.is_ok() {
		return Ok(());
	}

	debug_info!("Starting media last_access backfill");
	let timer = Instant::now();
	let now_secs = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();

	let all_keys = media.db.get_all_media_keys().await;
	let mut count: usize = 0;
	// Track already-backfilled IDs to avoid redundant writes for thumbnails/variants
	// M-2 note: this is a one-time migration, so loading the full table into memory
	// (all_keys + seen_local + seen_remote) is acceptable.  For the runtime retention
	// cycle, use stream_all_media_keys() instead to avoid the memory spike.
	let capacity = all_keys.len() / 2;
	let mut seen_local: std::collections::HashSet<String> = std::collections::HashSet::with_capacity(capacity);
	let mut seen_remote: std::collections::HashSet<(String, String)> = std::collections::HashSet::with_capacity(capacity);

	for key in &all_keys {
		// Extract MXC URI (first 0xFF-delimited segment)
		let mxc_bytes = key.split(|&b| b == 0xFF).next().unwrap_or(key);
		let Ok(mxc_str) = std::str::from_utf8(mxc_bytes) else {
			continue;
		};
		let mxc_uri: ruma::OwnedMxcUri = ruma::OwnedMxcUri::from(mxc_str);

		// Get mtime from storage provider (best-effort)
		let ts_secs = if let Some(object_meta) = media.head_meta(key).await {
			u64::try_from(object_meta.last_modified.timestamp())
				.unwrap_or(now_secs)
		} else {
			now_secs
		};

		let server_name_res = mxc_uri.server_name();
		let fallback = services.globals.server_name();
		let sn = server_name_res.unwrap_or(fallback);
		let is_local = services.globals.server_is_ours(sn);

		if is_local {
			if let Ok(media_id) = mxc_uri.media_id() {
				// Skip variants/thumbnails of an already-backfilled media_id
				if seen_local.insert(media_id.to_owned()) {
					media.db.set_local_last_access(media_id, ts_secs);
					count = count.saturating_add(1);
				}
			}
		} else {
			let Ok(sn) = mxc_uri.server_name() else { continue; };
			if let Ok(media_id) = mxc_uri.media_id() {
				let dedup_key = (sn.to_string(), media_id.to_owned());
				if seen_remote.insert(dedup_key) {
					media.db.set_remote_last_access(sn.as_str(), media_id, ts_secs);
					count = count.saturating_add(1);
				}
			}
		}
	}

	// Write completion marker
	db["global"].insert("feat_media_last_access", []);

	info!(
		count,
		elapsed = ?timer.elapsed(),
		"Media last_access backfill completed"
	);
	Ok(())
}
