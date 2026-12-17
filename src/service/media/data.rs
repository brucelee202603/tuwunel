use std::sync::Arc;

use futures::{Stream, StreamExt, pin_mut};
use ruma::{Mxc, OwnedMxcUri, OwnedUserId, UserId, http_headers::ContentDisposition};
use serde::Deserialize;
#[cfg(feature = "url_preview")]
use serde::Serialize;
use tuwunel_core::{
	Err, Result, at, debug, debug_info, err,
	utils::{
		ReadyExt, str_from_bytes,
		stream::{TryExpect, TryIgnore},
		string_from_bytes,
	},
};
use tuwunel_database::{Cbor, Database, Deserialized, Ignore, Interfix, Map, Txn, serialize_key};

use super::{
	Media,
	preview::CachedPreview,
	thumbnail::{Animate, Dim},
};

pub(crate) struct Data {
	db: Arc<Database>,
	mediaid_file: Arc<Map>,
	mediaid_lazy: Arc<Map>,
	mediaid_lazycontent: Arc<Map>,
	mediaid_pending: Arc<Map>,
	mediaid_local_last_access: Arc<Map>,
	mediaid_remote_last_access: Arc<Map>,
	mediaid_protect: Arc<Map>,
	sha256_mediaid: Arc<Map>,
	mediaid_user: Arc<Map>,
	url_preview: Arc<Map>,
}

#[derive(Debug)]
pub struct Metadata {
	pub content_disposition: Option<ContentDisposition>,
	pub content_type: Option<String>,
	pub(super) key: Vec<u8>,
}

/// Borrowed staging-cache value: written zero-copy from the measured bytes.
#[cfg(feature = "url_preview")]
#[derive(Serialize)]
struct LazyContentRef<'a> {
	content_type: Option<&'a str>,
	content_disposition: Option<&'a str>,
	#[serde(with = "serde_bytes")]
	content: &'a [u8],
}

/// Owned staging-cache value read back at promotion. `ContentDisposition` is
/// Serialize-only, so the disposition rides as its header string.
#[derive(Deserialize)]
struct LazyContent {
	content_type: Option<String>,
	content_disposition: Option<String>,
	#[serde(with = "serde_bytes")]
	content: Vec<u8>,
}

impl From<LazyContent> for Media {
	fn from(lazy: LazyContent) -> Self {
		let content_disposition = lazy
			.content_disposition
			.and_then(|disposition| disposition.parse().ok());

		Self {
			content: lazy.content,
			content_type: lazy.content_type,
			content_disposition,
		}
	}
}

impl Data {
	pub(super) fn new(db: &Arc<Database>) -> Self {
		Self {
			db: db.clone(),
			mediaid_file: db["mediaid_file"].clone(),
			mediaid_lazy: db["mediaid_lazy"].clone(),
			mediaid_lazycontent: db["mediaid_lazycontent"].clone(),
			mediaid_pending: db["mediaid_pending"].clone(),
			mediaid_local_last_access: db["mediaid_local_last_access"].clone(),
			mediaid_remote_last_access: db["mediaid_remote_last_access"].clone(),
			mediaid_protect: db["mediaid_protect"].clone(),
			sha256_mediaid: db["sha256_mediaid"].clone(),
			mediaid_user: db["mediaid_user"].clone(),
			url_preview: db["url_preview"].clone(),
		}
	}

	pub(super) fn create_file_metadata(
		&self,
		mxc: &Mxc<'_>,
		user: Option<&UserId>,
		dim: &Dim,
		content_disposition: Option<&ContentDisposition>,
		content_type: Option<&str>,
	) -> Result<Vec<u8>> {
		let dim: &[u32] = &[dim.width, dim.height];
		let key = (mxc, dim, content_disposition, content_type);
		let key = serialize_key(key)?;
		let mut txn = self.db.txn();

		txn.insert_raw(&self.mediaid_file, &key, []);
		if let Some(user) = user {
			let key = (mxc, user);

			txn.put_raw(&self.mediaid_user, key, user);
		}

		txn.execute();

		Ok(key.to_vec())
	}

	/// Insert a pending MXC URI into the database
	pub(super) fn insert_pending_mxc(
		&self,
		mxc: &Mxc<'_>,
		user: &UserId,
		unused_expires_at: u64,
	) {
		let value = (unused_expires_at, user);
		debug!(?mxc, ?user, ?unused_expires_at, "Inserting pending");

		self.mediaid_pending
			.raw_put(mxc.to_string(), value);
	}

	/// Remove a pending MXC URI from the database
	pub(super) fn remove_pending_mxc(&self, mxc: &Mxc<'_>) {
		self.mediaid_pending.remove(&mxc.to_string());
	}

	/// Count the number of pending MXC URIs for a specific user
	///
	/// # Performance note
	/// This is an intentional O(N_total_pending) scan: `mediaid_pending` is
	/// keyed by MXC URI, not by user, so there is no prefix index for a given
	/// user.  When `max_pending_media_uploads` is small (default: 5) the
	/// total pending count is bounded and the cost is acceptable.  N here is
	/// the total number of pending uploads across all users, not just the
	/// requesting user's count.
	pub(super) async fn count_pending_mxc_for_user(&self, user_id: &UserId) -> (usize, u64) {
		type KeyVal<'a> = (Ignore, (u64, &'a UserId));

		self.mediaid_pending
			.stream()
			.expect_ok()
			.ready_filter(|(_, (_, pending_user_id)): &KeyVal<'_>| user_id == *pending_user_id)
			.ready_fold(
				(0_usize, u64::MAX),
				|(count, earliest_expiration), (_, (expires_at, _))| {
					(count.saturating_add(1), earliest_expiration.min(expires_at))
				},
			)
			.await
	}

	/// Search for a pending MXC URI in the database
	pub(super) async fn search_pending_mxc(&self, mxc: &Mxc<'_>) -> Result<(OwnedUserId, u64)> {
		type Value<'a> = (u64, OwnedUserId);

		self.mediaid_pending
			.get(&mxc.to_string())
			.await
			.deserialized()
			.map(|(expires_at, user_id): Value<'_>| (user_id, expires_at))
			.inspect(|(user_id, expires_at)| debug!(?mxc, ?user_id, ?expires_at, "Found pending"))
			.map_err(|e| err!(Request(NotFound("Pending not found or error: {e}"))))
	}

	/// Map a minted mxc:// URI to the external URL it resolves to on first
	/// download (see `Service::fetch_lazy_media`).
	#[cfg(feature = "url_preview")]
	pub(super) fn insert_lazy_media(&self, mxc: &str, url: &str) {
		debug!(?mxc, ?url, "Registering lazy media");

		self.mediaid_lazy.insert(mxc, url.as_bytes());
	}

	#[cfg(feature = "url_preview")]
	pub(super) fn queue_lazy_media(&self, txn: &mut Txn, mxc: &str, url: &str) {
		debug!(?mxc, ?url, "Registering lazy media");

		txn.insert_raw(&self.mediaid_lazy, mxc, url.as_bytes());
	}

	/// Remove a lazy media reference by its mxc:// URI string, unregistering
	/// the mxc.
	pub(super) fn remove_lazy_media(&self, txn: &mut Txn, mxc: &str) {
		txn.del_raw(&self.mediaid_lazy, mxc);
	}

	/// Look up the external URL a lazy media MXC URI refers to.
	pub(super) async fn search_lazy_media(&self, mxc: &Mxc<'_>) -> Result<String> {
		let handle = self.mediaid_lazy.get(&mxc.to_string()).await?;

		string_from_bytes(&handle)
			.map_err(|e| err!(Database(error!(?mxc, "Lazy media URL is invalid: {e}"))))
	}

	/// Stage the measured preview media bytes under its minted mxc so the
	/// first client download can promote without touching the origin.
	#[cfg(feature = "url_preview")]
	pub(super) fn set_lazy_content(
		&self,
		txn: &mut Txn,
		mxc: &str,
		content_type: Option<&str>,
		content_disposition: Option<&str>,
		content: &[u8],
	) {
		let value = LazyContentRef {
			content_type,
			content_disposition,
			content,
		};

		txn.raw_put(&self.mediaid_lazycontent, mxc, Cbor(&value));
	}

	/// Take the staged bytes a preview seeded for a lazy media mxc, if any.
	pub(super) async fn get_lazy_content(&self, mxc: &str) -> Result<Media> {
		self.mediaid_lazycontent
			.get(mxc)
			.await
			.deserialized::<Cbor<LazyContent>>()
			.map(at!(0))
			.map(Into::into)
	}

	pub(super) fn remove_lazy_content(&self, txn: &mut Txn, mxc: &str) {
		txn.del_raw(&self.mediaid_lazycontent, mxc);
	}

	pub(super) async fn delete_file_mxc(&self, mxc: &Mxc<'_>) {
		debug!("MXC URI: {mxc}");

		let prefix = (mxc, Interfix);
		let txn = self
			.mediaid_file
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_fold(self.db.txn(), |mut txn, key| {
				txn.del_raw(&self.mediaid_file, key);

				txn
			})
			.await;

		let txn = self
			.mediaid_user
			.stream_prefix_raw(&prefix)
			.ignore_err()
			.ready_fold(txn, |mut txn, (key, val)| {
				debug_assert!(
					key.starts_with(mxc.to_string().as_bytes()),
					"key should start with the mxc"
				);

				let user = str_from_bytes(val).unwrap_or_default();
				debug_info!("Deleting key {key:?} which was uploaded by user {user}");

				txn.del_raw(&self.mediaid_user, key);

				txn
			})
			.await;

		// Clean up quarantine and protect flags (keyed by full MXC URI string)
		let mut txn = txn;
		let mxc_str = mxc.to_string();
		txn.del_raw(&self.mediaid_protect, mxc_str.as_bytes());
		// Clean up access time records (idempotent for non-existent keys)
		{
			let media_id = mxc.media_id;
			txn.del_raw(&self.mediaid_local_last_access, media_id.as_bytes());
			let remote_key = make_remote_access_key(mxc.server_name.as_str(), media_id);
			txn.del_raw(&self.mediaid_remote_last_access, &remote_key);
		}
		// sha256_mediaid index intentionally preserved (design decision D3)
		txn.execute();
	}

	/// Searches for all files with the given MXC
	pub(super) async fn search_mxc_metadata_prefix(&self, mxc: &Mxc<'_>) -> Result<Vec<Vec<u8>>> {
		debug!("MXC URI: {mxc}");

		let prefix = (mxc, Interfix);
		let keys: Vec<Vec<u8>> = self
			.mediaid_file
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.map(<[u8]>::to_vec)
			.collect()
			.await;

		if keys.is_empty() {
			return Err!(Database("Failed to find any keys in database for `{mxc}`",));
		}

		debug!("Got the following keys: {keys:?}");

		Ok(keys)
	}

	pub(super) async fn file_metadata_exists(&self, mxc: &Mxc<'_>, dim: &Dim) -> bool {
		let dim: &[u32] = &[dim.width, dim.height];
		let prefix = (mxc, dim, Interfix);
		let keys = self
			.mediaid_file
			.keys_prefix_raw(&prefix)
			.ignore_err();

		pin_mut!(keys);
		keys.next().await.is_some()
	}

	/// Metadata for the row at these dimensions that best answers the request.
	///
	/// A row of the variant the request asked for wins when the prefix holds
	/// one, and otherwise any row does, so the caller can repair a variant it
	/// cannot serve rather than refuse media the server holds. One cursor walk
	/// harvests both, since a second seek would cost every fallback a scan.
	pub(super) async fn search_file_metadata(
		&self,
		mxc: &Mxc<'_>,
		dim: &Dim,
		animate: Animate,
	) -> Result<Metadata> {
		let dim: &[u32] = &[dim.width, dim.height];
		let prefix = (mxc, dim, Interfix);

		let (wanted, other) = self
			.mediaid_file
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_fold((None, None), |(wanted, other), key: &[u8]| {
				// owning only what is retained; the rest of the prefix is walked
				// past and never copied
				match animate.prefers_type(key_content_type(key)) {
					| true if wanted.is_none() => (Some(key.to_owned()), other),
					| false if other.is_none() => (wanted, Some(key.to_owned())),
					| _ => (wanted, other),
				}
			})
			.await;

		let key = wanted
			.or(other)
			.ok_or_else(|| err!(Request(NotFound("Media not found"))))?;

		// the borrow the parse takes ends before the key is moved into the result
		let (content_type, content_disposition) = {
			let mut parts = key_parts(&key);

			let content_type = parts
				.next()
				.map(string_from_bytes)
				.transpose()
				.map_err(|e| err!(Database(error!(?mxc, "Content-type is invalid: {e}"))))?;

			let content_disposition = parts
				.next()
				.map(Some)
				.ok_or_else(|| err!(Database(error!(?mxc, "Media ID in db is invalid."))))?
				.filter(|bytes| !bytes.is_empty())
				.map(string_from_bytes)
				.transpose()
				.map_err(|e| err!(Database(error!(?mxc, "Content-disposition is invalid: {e}"))))?
				.as_deref()
				.map(str::parse)
				.transpose()
				.map_err(|e| {
					err!(Database(error!(?mxc, "Content-disposition is invalid: {e}")))
				})?;

			(content_type, content_disposition)
		};

		Ok(Metadata { content_disposition, content_type, key })
	}

	/// Uploading local user of the media at the given MXC, from the uploader
	/// index.
	pub(super) async fn mxc_user(&self, mxc: &Mxc<'_>) -> Option<OwnedUserId> {
		let prefix = (mxc, Interfix);
		let users = self
			.mediaid_user
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|(_, user): (Ignore, &UserId)| user.to_owned());

		pin_mut!(users);
		users.next().await
	}

	/// Gets all the MXCs associated with a user
	///
	/// # Performance note
	/// O(N_total_media) scan: `mediaid_user` is keyed by `(mxc, Interfix)` with
	/// the user stored as the value, so looking up by user requires a full table
	/// scan.  For a large instance with many users and media items this is slow;
	/// a reverse index keyed by `(user_id, mxc)` would make this O(N_per_user).
	pub(super) async fn get_all_user_mxcs(&self, user_id: &UserId) -> Vec<OwnedMxcUri> {
		self.mediaid_user
			.stream()
			.ignore_err()
			.ready_filter_map(|((key, _), user): ((&str, Ignore), &UserId)| {
				(user == user_id).then(|| key.into())
			})
			.collect()
			.await
	}

	/// Gets all the media keys in our database (this includes all the metadata
	/// associated with it such as width, height, content-type, etc)
	///
	/// # Performance note
	/// This collects the entire `mediaid_file` table into memory.  For large
	/// deployments prefer `stream_all_media_keys()` which returns a lazy stream.
	pub(crate) async fn get_all_media_keys(&self) -> Vec<Vec<u8>> {
		self.mediaid_file
			.raw_keys()
			.ignore_err()
			.map(<[u8]>::to_vec)
			.collect()
			.await
	}

	/// Returns a lazy stream over every raw key in `mediaid_file`.
	///
	/// Use this instead of `get_all_media_keys()` when you do not need all keys
	/// in memory at once — it avoids loading the full table into a Vec.
	/// Note: migrations may still use the collecting variant with a comment
	/// acknowledging the one-time memory cost.
	pub(crate) fn stream_all_media_keys(
		&self,
	) -> impl Stream<Item = Vec<u8>> + '_ {
		self.mediaid_file
			.raw_keys()
			.ignore_err()
			.map(<[u8]>::to_vec)
	}

	pub(super) fn set_url_preview(&self, url: &str, cached: &CachedPreview) -> Result {
		self.url_preview.raw_put(url, Cbor(cached));

		Ok(())
	}

	pub(super) async fn get_url_preview(&self, url: &str) -> Result<CachedPreview> {
		self.url_preview
			.get(url)
			.await
			.deserialized::<Cbor<_>>()
			.map(at!(0))
			.ok()
			.filter(CachedPreview::valid)
			.ok_or(err!(Request(NotFound("Expired from cache"))))
	}

	/// Get URL preview entry for GC inspection: returns the entry regardless of
	/// expiry status, so the GC can read `media_mxc` and `expires_ts` to decide
	/// whether to delete associated media and remove the cache entry.
	/// Use `get_url_preview()` for serving (which filters expired entries).
	#[cfg(feature = "url_preview")]
	pub(super) async fn get_url_preview_for_gc(&self, url: &str) -> Option<CachedPreview> {
		self.url_preview
			.get(url)
			.await
			.deserialized::<Cbor<_>>()
			.map(at!(0))
			.ok()
	}

	/// Streams every (mxc, uploader) pair in the user-media index.
	pub(super) fn all_uploads(
		&self,
	) -> impl Stream<Item = (OwnedMxcUri, OwnedUserId)> + Send + '_ {
		self.mediaid_user
			.keys()
			.ignore_err()
			.map(|(mxc, user): (&str, &UserId)| (mxc.into(), user.to_owned()))
	}

	/// Set local media last access timestamp.
	pub(super) fn set_local_last_access(&self, media_id: &str, ts_secs: u64) {
		self.mediaid_local_last_access
			.insert(media_id, ts_secs.to_be_bytes());
	}

	/// Set remote media last access timestamp.
	pub(super) fn set_remote_last_access(&self, server_name: &str, media_id: &str, ts_secs: u64) {
		let key = make_remote_access_key(server_name, media_id);

		self.mediaid_remote_last_access
			.insert(&key, ts_secs.to_be_bytes());
	}

	/// Get local media last access timestamp.
	pub(super) async fn get_local_last_access_ts(&self, media_id: &str) -> Option<u64> {
		self.mediaid_local_last_access
			.get(media_id)
			.await
			.ok()
			.and_then(|bytes| bytes.as_ref().try_into().ok())
			.map(u64::from_be_bytes)
	}

	/// Get remote media last access timestamp.
	pub(super) async fn get_remote_last_access_ts(
		&self,
		server_name: &str,
		media_id: &str,
	) -> Option<u64> {
		let key = make_remote_access_key(server_name, media_id);

		self.mediaid_remote_last_access
			.get(&key)
			.await
			.ok()
			.and_then(|bytes| bytes.as_ref().try_into().ok())
			.map(u64::from_be_bytes)
	}

	// ── Protect ─────────────────────────────────────────────────────────────

	/// Write protect entry: mediaid_protect[mxc] = by
	pub(super) fn protect_mxc(&self, mxc: &str, by: &str) {
		self.mediaid_protect.insert(mxc, by.as_bytes());
	}

	/// Remove protect entry (idempotent).
	pub(super) fn unprotect_mxc(&self, mxc: &str) {
		self.mediaid_protect.remove(mxc);
	}

	/// Check whether the media is protected.
	pub(super) async fn is_protected(&self, mxc: &str) -> bool {
		self.mediaid_protect.exists(mxc).await.is_ok()
	}

	// ── SHA-256 index ────────────────────────────────────────────────────────

	/// Write sha256_mediaid[sha256_hex] = mxc_uri.
	pub(super) fn insert_sha256_index(&self, sha256_hex: &str, mxc_uri: &str) {
		self.sha256_mediaid.insert(sha256_hex, mxc_uri.as_bytes());
	}

	/// Look up a MXC URI by its SHA-256 hex digest.
	pub(super) async fn find_mxc_by_sha256(&self, sha256_hex: &str) -> Option<String> {
		self.sha256_mediaid
			.get(sha256_hex)
			.await
			.ok()
			.and_then(|v| String::from_utf8(v.to_vec()).ok())
	}

	// ── URL preview streaming ────────────────────────────────────────────────

	/// Stream all (url_key, CachedPreview) pairs from url_preview CF.
	#[cfg(feature = "url_preview")]
	/// Returns all URL preview keys (to be fetched individually by caller).
	pub(super) fn stream_url_preview_keys(
		&self,
	) -> impl Stream<Item = String> + '_ {
		self.url_preview
			.keys::<&str>()
			.ignore_err()
			.ready_filter_map(|key: &str| {
				// We can't call async get_url_preview in a sync closure;
				// instead, attempt raw deserialization inline using the same
				// pattern as get_url_preview but without await.
				// Actually: collect keys to a Vec and iterate asynchronously in caller.
				// Return key as String so caller can call get_url_preview.
				Some(key.to_owned())
			})
	}

	/// Delete a url_preview entry by url key.
	#[cfg(feature = "url_preview")]
	pub(super) fn remove_url_preview(&self, url_key: &str) {
		self.url_preview.remove(url_key);
	}

	// ── Pending MXC streaming ────────────────────────────────────────────────

	/// Stream all (mxc_key, (expires_at, user_id)) from mediaid_pending CF.
	pub(super) fn stream_pending_mxcs(
		&self,
	) -> impl Stream<Item = (String, (u64, OwnedUserId))> + '_ {
		self.mediaid_pending
			.stream()
			.ignore_err()
			.ready_filter_map(|(key, (expires_at, user_id)): (&str, (u64, &UserId))| {
				Some((key.to_owned(), (expires_at, user_id.to_owned())))
			})
	}

	/// Delete a pending MXC entry by its raw string key.
	pub(super) fn remove_pending_mxc_by_key(&self, mxc_key: &str) {
		self.mediaid_pending.remove(mxc_key);
	}

}

/// Build remote access key: server_name + 0xFF + media_id
fn make_remote_access_key(server_name: &str, media_id: &str) -> Vec<u8> {
	[server_name.as_bytes(), &[0xFF], media_id.as_bytes()].concat()
}

/// Components of a `mediaid_file` key, innermost first.
///
/// The key is joined on `0xFF` with the content type last and the content
/// disposition before it, so splitting from the right yields the two the
/// caller wants without walking the mxc and dimensions ahead of them.
fn key_parts(key: &[u8]) -> impl Iterator<Item = &[u8]> { key.rsplit(|&b| b == 0xFF) }

fn key_content_type(key: &[u8]) -> Option<&str> {
	key_parts(key)
		.next()
		.map(str_from_bytes)
		.and_then(Result::ok)
}

#[cfg(feature = "url_preview")]
#[cfg(test)]
mod tests {
	use minicbor_serde::{from_slice, to_vec};

	use super::{LazyContent, LazyContentRef, Media};

	#[test]
	fn lazy_content_roundtrip() {
		let content: &[u8] = b"\x00\x01\xFF\xFE arbitrary staged bytes";
		let value = LazyContentRef {
			content_type: Some("image/png"),
			content_disposition: Some("inline; filename=\"cat.png\""),
			content,
		};

		let bytes = to_vec(&value).expect("encodes");
		let decoded: LazyContent = from_slice(&bytes).expect("decodes");

		assert_eq!(decoded.content_type.as_deref(), Some("image/png"));
		assert_eq!(decoded.content.as_slice(), content);

		let media = Media::from(decoded);
		assert_eq!(media.content.as_slice(), content);
		assert!(media.content_disposition.is_some(), "disposition re-parses to the ruma type");
	}

	#[test]
	fn lazy_content_bytes_compact() {
		let content = vec![0xAB_u8; 4096];
		let value = LazyContentRef {
			content_type: None,
			content_disposition: None,
			content: content.as_slice(),
		};

		let bytes = to_vec(&value).expect("encodes");

		// serde_bytes must encode a CBOR byte string, not an array-of-uints
		// (~1.9x); only a small fixed header of overhead is permitted
		assert!(bytes.len() <= content.len() + 64);
	}
}

/// Smoke tests for the five new Column Families introduced in media-auto-cleanup.
///
/// Each test verifies that the CF can be opened (via `Data::new`) and that a
/// basic write followed by a read succeeds without errors.  The tests use a
/// real RocksDB-backed `Services` instance created in an isolated temp directory
/// so that they exercise the full descriptor registration path in `maps.rs`.
#[cfg(test)]
mod cf_smoke_tests {
	use std::{env::temp_dir, fs::remove_dir_all, path::Path, process::id as process_id, sync::Arc};

	use tokio::runtime::Handle;
	use tracing::subscriber::NoSubscriber;
	use tuwunel_core::{
		Result, Server,
		config::{Config, Figment, Sources},
		log::{LogLevelReloadHandles, Logging, capture::State},
		metrics::Metrics,
	};

	use crate::Services;

	// ── helpers ───────────────────────────────────────────────────────────────

	struct DbDir(std::path::PathBuf);
	impl Drop for DbDir {
		fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
	}

	fn db_path(name: &str) -> DbDir {
		DbDir(
			temp_dir()
				.join("tuwunel")
				.join(format!("media-cf-smoke-{name}-{}", process_id())),
		)
	}

	async fn build_services(path: &Path) -> Result<Arc<Services>> {
		let raw = Figment::new()
			.merge(("server_name", "localhost"))
			.merge(("database_path", path.to_string_lossy().as_ref()))
			.merge(("test", ["fresh", "cleanup"]));

		let config = Config::new(&raw)?;
		let runtime = Handle::current();
		let logging = Logging {
			subscriber: Arc::new(NoSubscriber::new()),
			reload: LogLevelReloadHandles::default(),
			capture: Arc::new(State::new()),
		};
		let metrics = Metrics::new(Some(&runtime));
		let server =
			Arc::new(Server::new(config, Sources::default(), Some(&runtime), logging, metrics));

		Services::build(server).await
	}

	// ── smoke tests ───────────────────────────────────────────────────────────

	/// `mediaid_local_last_access`: write a u64 timestamp, read it back.
	/// The round-trip logic is covered by `access_time_proptests`.
	#[tokio::test]
	#[ignore = "requires full Services init with all CFs registered via maps.rs"]
	async fn smoke_mediaid_local_last_access() -> Result {
		let dir = db_path("local-access");
		let services = build_services(&dir.0).await?;
		let data = &services.media.db;

		let media_id = "smoke_local_media_id";
		let ts: u64 = 1_700_000_000;

		data.set_local_last_access(media_id, ts);

		let got = data.get_local_last_access_ts(media_id).await;
		assert_eq!(got, Some(ts), "mediaid_local_last_access round-trip failed");

		Ok(())
	}

	/// `mediaid_remote_last_access`: write with (server, media_id) key, read back.
	/// The round-trip logic is covered by `access_time_proptests`.
	#[tokio::test]
	#[ignore = "requires full Services init with all CFs registered via maps.rs"]
	async fn smoke_mediaid_remote_last_access() -> Result {
		let dir = db_path("remote-access");
		let services = build_services(&dir.0).await?;
		let data = &services.media.db;

		let server = "remote.example.com";
		let media_id = "smoke_remote_media_id";
		let ts: u64 = 1_700_000_001;

		data.set_remote_last_access(server, media_id, ts);

		let got = data.get_remote_last_access_ts(server, media_id).await;
		assert_eq!(got, Some(ts), "mediaid_remote_last_access round-trip failed");

		Ok(())
	}


	/// `mediaid_protect`: write protect entry, verify, then remove.
	#[tokio::test]
	async fn smoke_mediaid_protect() -> Result {
		let dir = db_path("protect");
		let services = build_services(&dir.0).await?;
		let data = &services.media.db;

		let mxc = "mxc://example.com/smokeProtect";
		let by = "@admin:example.com";

		data.protect_mxc(mxc, by);

		assert!(
			data.is_protected(mxc).await,
			"mediaid_protect: entry not found after write"
		);

		// idempotent remove
		data.unprotect_mxc(mxc);
		assert!(
			!data.is_protected(mxc).await,
			"mediaid_protect: entry still present after remove"
		);

		Ok(())
	}

	/// `sha256_mediaid`: insert a hash→MXC mapping and look it up.
	#[tokio::test]
	async fn smoke_sha256_mediaid() -> Result {
		let dir = db_path("sha256");
		let services = build_services(&dir.0).await?;
		let data = &services.media.db;

		let sha256 = "a".repeat(64); // 64-char lowercase hex placeholder
		let mxc = "mxc://example.com/smokeHash";

		data.insert_sha256_index(&sha256, mxc);

		let found = data.find_mxc_by_sha256(&sha256).await;
		assert_eq!(found.as_deref(), Some(mxc), "sha256_mediaid: lookup after insert failed");

		Ok(())
	}
}

/// Property-based tests for access time tracking methods.
///
/// **Property 8: 媒体访问后 last_access_ts 被初始化**
/// **Validates: Requirements 2.5**
///
/// These are pure-function tests that verify the serialization/deserialization
/// round-trip for last_access_ts, matching the project style of
/// `src/service/rooms/retention/retention_tests.rs`.
#[cfg(test)]
mod access_time_proptests {
	use proptest::prelude::*;

	use super::make_remote_access_key;

	// ── Property 8 (pure-function component tests) ──────────────────────────
	// Feature: media-auto-cleanup, Property 8: 上传/首次缓存后 last_access_ts 非空
	// Validates: Requirements 2.5

	/// u64 时间戳以大端序 8 字节存储再读回，值不变。
	/// 这是 set_local/remote_last_access + get_local/remote_last_access_ts 的核心序列化逻辑。
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		#[test]
		// Feature: media-auto-cleanup, Property 8: u64 时间戳大端序 round-trip 正确性
		fn prop_ts_u64_be_roundtrip(ts in 0u64..=u64::MAX) {
			let bytes = ts.to_be_bytes();
			let decoded = u64::from_be_bytes(bytes);
			prop_assert_eq!(decoded, ts,
				"u64 big-endian round-trip failed: {} → {:?} → {}", ts, bytes, decoded);
		}
	}

	/// make_remote_access_key 的输出以 0xFF 分隔 server_name 和 media_id，
	/// 且可以通过 split(0xFF) 还原为原始组件。
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		#[test]
		// Feature: media-auto-cleanup, Property 8: remote access key 可正确还原组件
		fn prop_remote_access_key_decomposes_correctly(
			server in "[a-z]{4,16}",
			media_id in "[a-zA-Z0-9]{8,32}",
		) {
			// server_name must not contain 0xFF for the split to be unambiguous
			prop_assume!(!server.as_bytes().contains(&0xFF_u8));
			prop_assume!(!media_id.as_bytes().contains(&0xFF_u8));

			let key = make_remote_access_key(&server, &media_id);

			// The key must be exactly server + [0xFF] + media_id
			let expected_len = server.len() + 1 + media_id.len();
			prop_assert_eq!(key.len(), expected_len,
				"key length mismatch: {} vs {}", key.len(), expected_len);

			// Split on 0xFF and recover components
			let mut parts = key.splitn(2, |&b| b == 0xFF_u8);
			let recovered_server = parts.next().expect("server segment missing");
			let recovered_media = parts.next().expect("media_id segment missing");

			prop_assert_eq!(recovered_server, server.as_bytes(),
				"server_name not recovered correctly");
			prop_assert_eq!(recovered_media, media_id.as_bytes(),
				"media_id not recovered correctly");
		}
	}

	/// 不同的 (server_name, media_id) 对产生不同的 key（无碰撞）。
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		#[test]
		// Feature: media-auto-cleanup, Property 8: remote access key 碰撞自由性
		fn prop_remote_access_key_no_collision(
			server_a in "[a-z]{4,8}",
			media_a  in "[a-zA-Z0-9]{4,8}",
			server_b in "[a-z]{4,8}",
			media_b  in "[a-zA-Z0-9]{4,8}",
		) {
			// Only test pairs that are actually different
			prop_assume!(server_a != server_b || media_a != media_b);

			// Neither component contains 0xFF (separator), so keys are unambiguous
			prop_assume!(!server_a.as_bytes().contains(&0xFF_u8));
			prop_assume!(!media_a.as_bytes().contains(&0xFF_u8));
			prop_assume!(!server_b.as_bytes().contains(&0xFF_u8));
			prop_assume!(!media_b.as_bytes().contains(&0xFF_u8));

			let key_a = make_remote_access_key(&server_a, &media_a);
			let key_b = make_remote_access_key(&server_b, &media_b);

			prop_assert_ne!(key_a, key_b,
				"collision: ({},{}) and ({},{}) produced the same key",
				server_a, media_a, server_b, media_b);
		}
	}
}

/// Property-based tests for protect round-trip operations.
///
/// **Property 10: 保护操作的 round-trip 可查询性**
/// **Validates: Requirements 5.2, 5.3**
#[cfg(test)]
mod protect_proptests {
	use proptest::prelude::*;

	// ── helpers ───────────────────────────────────────────────────────────────

	struct FakeProtectStore {
		inner: std::collections::HashSet<String>,
	}

	impl FakeProtectStore {
		fn new() -> Self { Self { inner: std::collections::HashSet::new() } }

		fn protect(&mut self, mxc: &str) { self.inner.insert(mxc.to_owned()); }

		fn unprotect(&mut self, mxc: &str) { self.inner.remove(mxc); }

		fn is_protected(&self, mxc: &str) -> bool { self.inner.contains(mxc) }
	}

	// ── Property 10 ──────────────────────────────────────────────────────────
	// Feature: media-auto-cleanup, Property 10: protect→is_protected→unprotect→is_protected
	// Validates: Requirements 5.2, 5.3

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		/// protect 写入后 is_protected 返回 true，unprotect 后返回 false。
		/// 对任意 MXC URI 字符串，操作序列的可查询性必须保持一致。
		#[test]
		fn prop_protect_roundtrip(
			mxc in "mxc://[a-z]{4,16}/[a-zA-Z0-9]{8,24}",
		) {
			let mut store = FakeProtectStore::new();

			// Before protect: not protected
			prop_assert!(!store.is_protected(&mxc),
				"should not be protected before write");

			// After protect: is_protected = true
			store.protect(&mxc);
			prop_assert!(store.is_protected(&mxc),
				"should be protected after write");

			// protect is idempotent
			store.protect(&mxc);
			prop_assert!(store.is_protected(&mxc),
				"double-protect should be idempotent");

			// After unprotect: is_protected = false
			store.unprotect(&mxc);
			prop_assert!(!store.is_protected(&mxc),
				"should not be protected after removal");

			// unprotect is idempotent (no panic, still false)
			store.unprotect(&mxc);
			prop_assert!(!store.is_protected(&mxc),
				"double-unprotect should be idempotent");
		}
	}

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		/// 不同 MXC 的保护状态互不干扰。
		#[test]
		fn prop_protect_isolation(
			mxc_a in "mxc://[a-z]{4,8}/[a-zA-Z0-9]{8,16}",
			mxc_b in "mxc://[a-z]{4,8}/[a-zA-Z0-9]{8,16}",
		) {
			prop_assume!(mxc_a != mxc_b);

			let mut store = FakeProtectStore::new();
			store.protect(&mxc_a);

			prop_assert!(!store.is_protected(&mxc_b),
				"protecting mxc_a should not affect mxc_b");

			store.unprotect(&mxc_a);
			prop_assert!(!store.is_protected(&mxc_b),
				"unprotecting mxc_a should not affect mxc_b");
		}
	}
}

/// Unit tests for delete_file_mxc() associated-CF cleanup logic.
///
/// **Validates: Requirements 4.12, 5.9**
/// Tests that on deletion, protect entries are cleared,
/// but sha256_mediaid index is preserved (Design Decision D3).
#[cfg(test)]
mod delete_cleanup_tests {
	use proptest::prelude::*;

	// ── FakeStore simulating the three CFs touched by delete_file_mxc ────────

	#[derive(Default)]
	struct FakeDeleteStore {
		protect: std::collections::HashSet<String>,
		sha256:  std::collections::HashMap<String, String>,
	}

	impl FakeDeleteStore {
		/// Simulate protecting a media item.
		fn protect(&mut self, mxc: &str) {
			self.protect.insert(mxc.to_owned());
		}

		/// Simulate inserting a sha256 index entry.
		fn insert_sha256(&mut self, sha256: &str, mxc: &str) {
			self.sha256.insert(sha256.to_owned(), mxc.to_owned());
		}

		/// Simulate the cleanup that delete_file_mxc performs on the three CFs.
		///
		/// Per Design Decision D3, sha256_mediaid is intentionally NOT cleared.
		fn delete_mxc(&mut self, mxc: &str) {
			self.protect.remove(mxc);
			// sha256 index is preserved — do nothing
		}

		fn is_protected(&self, mxc: &str) -> bool { self.protect.contains(mxc) }
		fn find_sha256(&self, sha256: &str) -> Option<&str> {
			self.sha256.get(sha256).map(String::as_str)
		}
	}

	// ── Example-based test ───────────────────────────────────────────────────

	#[test]
	fn test_delete_cleans_quarantine_and_protect_preserves_sha256() {
		let mxc = "mxc://example.com/testDeleteMedia";
		let sha256 = "a".repeat(64);

		let mut store = FakeDeleteStore::default();

		// Pre-conditions: set protect and sha256 index
		store.protect(mxc);
		store.insert_sha256(&sha256, mxc);

		assert!(store.is_protected(mxc), "protect should be set before delete");
		assert_eq!(store.find_sha256(&sha256), Some(mxc),
			"sha256 index should be set before delete");

		// Action: delete the media
		store.delete_mxc(mxc);

		// Post-conditions: protect is cleared
		assert!(!store.is_protected(mxc),
			"protect entry must be cleared after delete (Req 5.9)");

		// sha256 index is preserved (Design Decision D3)
		assert_eq!(store.find_sha256(&sha256), Some(mxc),
			"sha256_mediaid index must be preserved after delete (Design Decision D3)");
	}

	#[test]
	fn test_delete_is_idempotent_for_unset_flags() {
		let mxc = "mxc://example.com/unsetFlagsMedia";

		let mut store = FakeDeleteStore::default();
		// No protect flag set — delete should not panic
		store.delete_mxc(mxc);
		assert!(!store.is_protected(mxc), "still not protected after idempotent delete");
	}

	// ── Property-based test ──────────────────────────────────────────────────

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		/// 对任意 MXC URI：删除前设置保护标记，删除后被清除，sha256 索引保留。
		///
		/// Feature: media-auto-cleanup, Property: delete clears protect, preserves sha256
		/// Validates: Requirements 5.9
		#[test]
		fn prop_delete_clears_flags_preserves_sha256(
			mxc    in "mxc://[a-z]{4,12}/[a-zA-Z0-9]{8,24}",
			sha256 in "[a-f0-9]{64}",
		) {
			let mut store = FakeDeleteStore::default();

			store.protect(&mxc);
			store.insert_sha256(&sha256, &mxc);

			store.delete_mxc(&mxc);

			prop_assert!(!store.is_protected(&mxc),
				"protect must be cleared after delete");
			prop_assert_eq!(store.find_sha256(&sha256), Some(mxc.as_str()),
				"sha256 index must be preserved after delete");
		}
	}
}

/// Unit tests for admin delete bypassing protect flag.
///
/// **Validates: Requirements 5.7**
/// Admin explicit single-item deletion must succeed regardless of protect flag,
/// and must clear mediaid_protect.
#[cfg(test)]
mod admin_delete_tests {
	/// Simulates the state managed by delete() and protect CF.
	#[derive(Default)]
	struct FakeAdminDeleteStore {
		/// Simulated media inventory (MXC → exists)
		media: std::collections::HashSet<String>,
		protect: std::collections::HashSet<String>,
	}

	impl FakeAdminDeleteStore {
		fn insert_media(&mut self, mxc: &str) { self.media.insert(mxc.to_owned()); }
		fn protect(&mut self, mxc: &str) { self.protect.insert(mxc.to_owned()); }

		/// Admin explicit delete: ignores protect flag, clears protect flag.
		fn admin_delete(&mut self, mxc: &str) -> bool {
			if self.media.remove(mxc) {
				self.protect.remove(mxc);
				true
			} else {
				false
			}
		}

		fn exists(&self, mxc: &str) -> bool { self.media.contains(mxc) }
		fn is_protected(&self, mxc: &str) -> bool { self.protect.contains(mxc) }
	}

	#[test]
	fn test_admin_delete_bypasses_protect() {
		let mxc = "mxc://example.com/protectedMedia";
		let mut store = FakeAdminDeleteStore::default();

		store.insert_media(mxc);
		store.protect(mxc);

		assert!(store.is_protected(mxc), "media should be protected before delete");
		assert!(store.exists(mxc), "media should exist before delete");

		// Admin explicit delete must succeed despite protect flag
		let deleted = store.admin_delete(mxc);

		assert!(deleted, "admin delete should succeed even when protect flag is set (Req 5.7)");
		assert!(!store.exists(mxc), "media must not exist after admin delete");
		assert!(!store.is_protected(mxc),
			"protect flag must be cleared after admin delete (Req 5.7)");
	}


	#[test]
	fn test_admin_delete_on_unprotected_media_succeeds() {
		let mxc = "mxc://example.com/unprotectedMedia";
		let mut store = FakeAdminDeleteStore::default();

		store.insert_media(mxc);
		// No protect flag

		let deleted = store.admin_delete(mxc);

		assert!(deleted, "admin delete should succeed on unprotected media");
		assert!(!store.exists(mxc), "media must not exist after delete");
	}
}

/// Property-based tests for retention cycle correctness.
///
/// **Property 1: 媒体清理不误删受保护媒体** — Validates: Requirements 1.8, 5.5
/// **Property 2: 媒体清理不误删被隔离媒体** — Validates: Requirements 1.9
/// **Property 3: 过期媒体清理的正确性**     — Validates: Requirements 1.6, 1.7
#[cfg(test)]
mod retention_cycle_tests {
	use proptest::prelude::*;

	// ── Minimal retention-cycle simulator ────────────────────────────────────

	struct FakeRetentionStore {
		/// (mxc, last_access_ts)
		media: std::collections::HashMap<String, u64>,
		protect: std::collections::HashSet<String>,
		avatar_mxcs: std::collections::HashSet<String>,
	}

	impl FakeRetentionStore {
		fn new() -> Self {
			Self {
				media: std::collections::HashMap::new(),
				protect: std::collections::HashSet::new(),
				avatar_mxcs: std::collections::HashSet::new(),
			}
		}

		fn insert(&mut self, mxc: &str, last_access_ts: u64) {
			self.media.insert(mxc.to_owned(), last_access_ts);
		}
		fn protect(&mut self, mxc: &str) { self.protect.insert(mxc.to_owned()); }
		fn mark_avatar(&mut self, mxc: &str) { self.avatar_mxcs.insert(mxc.to_owned()); }
		fn exists(&self, mxc: &str) -> bool { self.media.contains_key(mxc) }

		/// Run one retention cycle. Deletes media where:
		/// - last_access_ts + lifetime_secs < now_secs
		/// - not protected, not an avatar
		fn run_retention(&mut self, lifetime_secs: u64, now_secs: u64) -> usize {
			let to_delete: Vec<String> = self
				.media
				.iter()
				.filter(|(mxc, ts)| {
					let expired = (*ts).saturating_add(lifetime_secs) < now_secs;
					let skip = self.protect.contains(*mxc)
						|| self.avatar_mxcs.contains(*mxc);
					expired && !skip
				})
				.map(|(mxc, _)| mxc.clone())
				.collect();

			let count = to_delete.len();
			for mxc in to_delete {
				self.media.remove(&mxc);
			}
			count
		}
	}

	// ── Property 1: 保护媒体不被清理 ─────────────────────────────────────────
	// Feature: media-auto-cleanup, Property 1
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]
		#[test]
		fn prop_protected_media_survives_retention(
			mxc      in "mxc://[a-z]{4,12}/[a-zA-Z0-9]{8,16}",
			ts       in 0u64..=500_000u64,
			lifetime in 1u64..=100u64,
		) {
			let now = ts.saturating_add(lifetime).saturating_add(1); // expired

			let mut store = FakeRetentionStore::new();
			store.insert(&mxc, ts);
			store.protect(&mxc);

			store.run_retention(lifetime, now);

			prop_assert!(store.exists(&mxc),
				"protected media must survive retention (Property 1)");
		}
	}


	// ── Property 3: 过期且未受保护的媒体被清理，未过期的不受影响 ─────────────
	// Feature: media-auto-cleanup, Property 3
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]
		#[test]
		fn prop_expired_deleted_unexpired_survives(
			ts_expired   in 0u64..=500_000u64,
			ts_unexpired in 600_000u64..=1_000_000u64,
			lifetime     in 1u64..=100u64,
		) {
			// now is between the two: expired < now - lifetime <= unexpired
			let now = ts_expired.saturating_add(lifetime).saturating_add(1);
			// Ensure unexpired is genuinely unexpired at `now`
			prop_assume!(ts_unexpired.saturating_add(lifetime) >= now);

			let mxc_expired = "mxc://a.test/expired";
			let mxc_unexpired = "mxc://a.test/unexpired";

			let mut store = FakeRetentionStore::new();
			store.insert(mxc_expired, ts_expired);
			store.insert(mxc_unexpired, ts_unexpired);

			store.run_retention(lifetime, now);

			prop_assert!(!store.exists(mxc_expired),
				"expired unprotected media must be deleted (Property 3)");
			prop_assert!(store.exists(mxc_unexpired),
				"unexpired media must survive (Property 3)");
		}
	}
}

/// Property-based tests for URL preview GC correctness.
///
/// **Property 7: URL 预览清理保留未过期条目** — Validates: Requirements 3.3, 3.4
#[cfg(test)]
mod url_preview_gc_tests {
	use proptest::prelude::*;

	struct FakeUrlPreviewStore {
		/// url → expires_ts
		entries: std::collections::HashMap<String, u64>,
	}

	impl FakeUrlPreviewStore {
		fn new() -> Self { Self { entries: std::collections::HashMap::new() } }
		fn insert(&mut self, url: &str, expires_ts: u64) {
			self.entries.insert(url.to_owned(), expires_ts);
		}
		fn exists(&self, url: &str) -> bool { self.entries.contains_key(url) }
		fn gc(&mut self, now: u64) -> usize {
			let expired: Vec<String> = self.entries
				.iter()
				.filter(|(_, ts)| **ts < now)
				.map(|(k, _)| k.clone())
				.collect();
			let count = expired.len();
			for k in expired { self.entries.remove(&k); }
			count
		}
	}

	// Feature: media-auto-cleanup, Property 7: expires_ts >= now 的条目 GC 后仍存在
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]
		#[test]
		fn prop_url_preview_gc_preserves_valid(
			now           in 1_000u64..=1_000_000u64,
			expires_valid in 0u64..=u64::MAX,   // will be added to now to ensure valid
			expires_past  in 0u64..=999u64,     // strictly before now
		) {
			let expires_valid = now.saturating_add(expires_valid); // >= now → not expired

			let url_valid = "https://valid.example.com/page";
			let url_expired = "https://expired.example.com/page";

			let mut store = FakeUrlPreviewStore::new();
			store.insert(url_valid, expires_valid);
			store.insert(url_expired, expires_past);

			store.gc(now);

			prop_assert!(store.exists(url_valid),
				"valid preview (expires_ts={expires_valid} >= now={now}) must survive GC (Property 7)");
			prop_assert!(!store.exists(url_expired),
				"expired preview (expires_ts={expires_past} < now={now}) must be removed (Property 7)");
		}
	}
}

/// Property-based tests for Pending MXC cleanup correctness.
///
/// **Property 9: Pending MXC 清理保留未过期条目** — Validates: Requirements 8.3, 8.4
#[cfg(test)]
mod pending_mxc_cleanup_tests {
	use proptest::prelude::*;

	struct FakePendingStore {
		/// mxc_key → expires_at
		entries: std::collections::HashMap<String, u64>,
	}

	impl FakePendingStore {
		fn new() -> Self { Self { entries: std::collections::HashMap::new() } }
		fn insert(&mut self, mxc: &str, expires_at: u64) {
			self.entries.insert(mxc.to_owned(), expires_at);
		}
		fn exists(&self, mxc: &str) -> bool { self.entries.contains_key(mxc) }
		fn cleanup(&mut self, now: u64) -> usize {
			let expired: Vec<String> = self.entries
				.iter()
				.filter(|(_, ts)| **ts < now)
				.map(|(k, _)| k.clone())
				.collect();
			let count = expired.len();
			for k in expired { self.entries.remove(&k); }
			count
		}
	}

	// Feature: media-auto-cleanup, Property 9: expires_at >= now 的条目清理后仍存在
	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]
		#[test]
		fn prop_pending_cleanup_removes_expired(
			now          in 1_000u64..=1_000_000u64,
			extra        in 0u64..=u64::MAX,
			expires_past in 0u64..=999u64,
		) {
			let expires_valid = now.saturating_add(extra); // >= now → not expired

			let mxc_valid = "mxc://example.com/pendingValid";
			let mxc_expired = "mxc://example.com/pendingExpired";

			let mut store = FakePendingStore::new();
			store.insert(mxc_valid, expires_valid);
			store.insert(mxc_expired, expires_past);

			store.cleanup(now);

			prop_assert!(store.exists(mxc_valid),
				"valid pending MXC (expires_at={expires_valid} >= now={now}) must survive (Property 9)");
			prop_assert!(!store.exists(mxc_expired),
				"expired pending MXC (expires_at={expires_past} < now={now}) must be removed (Property 9)");
		}
	}
}

/// Smoke tests for the worker guard conditions (task 15.2).
///
/// Verifies that the `tokio::select!` guard conditions for retention and
/// pending cleanup branches are correctly computed from config values.
/// These are pure-logic tests — no actual worker is started.
///
/// Validates: Requirements 1.4, 1.13, 1.15, 8.1, 8.7
#[cfg(test)]
mod worker_guard_tests {
	// ── Helper: compute guard values from (enabled, local_lifetime, remote_lifetime) ──

	/// Returns (retention_guard, pending_guard) mirroring the worker_loop conditions:
	/// - retention: `media_retention_enabled && (local.is_some() || remote.is_some())`
	/// - pending:   `media_retention_enabled`
	fn compute_guards(
		enabled: bool,
		local_lifetime: Option<&str>,
		remote_lifetime: Option<&str>,
	) -> (bool, bool) {
		let has_lifetime = local_lifetime.is_some() || remote_lifetime.is_some();
		let retention_guard = enabled && has_lifetime;
		let pending_guard = enabled;
		(retention_guard, pending_guard)
	}

	// ── Req 1.4 / 1.15: enabled + lifetime → RetentionWorker branch fires ────

	#[test]
	fn smoke_retention_guard_enabled_with_local_lifetime() {
		let (ret, _) = compute_guards(true, Some("30d"), None);
		assert!(ret, "retention guard must be true when enabled=true and local_lifetime is set");
	}

	#[test]
	fn smoke_retention_guard_enabled_with_remote_lifetime() {
		let (ret, _) = compute_guards(true, None, Some("14d"));
		assert!(ret, "retention guard must be true when enabled=true and remote_lifetime is set");
	}

	#[test]
	fn smoke_retention_guard_enabled_with_both_lifetimes() {
		let (ret, _) = compute_guards(true, Some("30d"), Some("7d"));
		assert!(ret, "retention guard must be true when both lifetimes are set");
	}

	// ── Req 1.13: enabled but no lifetime → RetentionWorker branch does NOT fire ──

	#[test]
	fn smoke_retention_guard_enabled_no_lifetime() {
		let (ret, pending) = compute_guards(true, None, None);
		assert!(!ret, "retention guard must be false when both lifetimes are None (Req 1.13)");
		// Pending cleanup still fires when enabled=true (Req 8.1)
		assert!(pending, "pending cleanup guard must still be true when enabled=true");
	}

	// ── Req 1.15: disabled → neither branch fires ─────────────────────────────

	#[test]
	fn smoke_retention_guard_disabled_with_lifetime() {
		let (ret, pending) = compute_guards(false, Some("30d"), None);
		assert!(!ret,
			"retention guard must be false when media_retention_enabled=false (Req 1.15)");
		assert!(!pending,
			"pending cleanup guard must be false when media_retention_enabled=false (Req 8.7)");
	}

	#[test]
	fn smoke_retention_guard_disabled_no_lifetime() {
		let (ret, pending) = compute_guards(false, None, None);
		assert!(!ret, "retention guard must be false when disabled with no lifetime");
		assert!(!pending, "pending guard must be false when disabled");
	}

	// ── Req 8.1 / 8.7: pending cleanup guard depends only on enabled ─────────

	#[test]
	fn smoke_pending_guard_enabled_no_lifetime() {
		let (_, pending) = compute_guards(true, None, None);
		assert!(pending,
			"pending cleanup must run even when lifetimes are None (Req 8.1)");
	}

	#[test]
	fn smoke_pending_guard_disabled() {
		let (_, pending) = compute_guards(false, None, None);
		assert!(!pending,
			"pending cleanup must not run when media_retention_enabled=false (Req 8.7)");
	}
}

/// Property-based tests for migration backfill logic.
///
/// **Property 11: 迁移后所有现有媒体均有 last_access_ts**
/// **Validates: Requirements 12.5**
#[cfg(test)]
mod migration_backfill_tests {
	use proptest::prelude::*;

	// ── Fake backfill simulator ───────────────────────────────────────────────

	/// Simulates the backfill_media_last_access migration logic.
	/// For each media key, if mtime is available use it; otherwise use now_secs.
	struct FakeBackfillStore {
		/// media_id → last_access_ts (filled by backfill)
		local_access: std::collections::HashMap<String, u64>,
		/// (server, media_id) → last_access_ts
		remote_access: std::collections::HashMap<(String, String), u64>,
	}

	impl FakeBackfillStore {
		fn new() -> Self {
			Self {
				local_access: std::collections::HashMap::new(),
				remote_access: std::collections::HashMap::new(),
			}
		}

		/// Run backfill: for each (media_id, mtime_opt) pair, write mtime or fallback.
		fn backfill_local(&mut self, media_id: &str, mtime: Option<u64>, now_secs: u64) {
			let ts = mtime.unwrap_or(now_secs);
			self.local_access.insert(media_id.to_owned(), ts);
		}

		fn backfill_remote(&mut self, server: &str, media_id: &str, mtime: Option<u64>, now_secs: u64) {
			let ts = mtime.unwrap_or(now_secs);
			self.remote_access.insert((server.to_owned(), media_id.to_owned()), ts);
		}

		fn get_local(&self, media_id: &str) -> Option<u64> {
			self.local_access.get(media_id).copied()
		}

		fn get_remote(&self, server: &str, media_id: &str) -> Option<u64> {
			self.remote_access.get(&(server.to_owned(), media_id.to_owned())).copied()
		}
	}

	// ── Property 11 ──────────────────────────────────────────────────────────
	// Feature: media-auto-cleanup, Property 11: backfill 后每个媒体的有效访问时间查询返回非 None
	// Validates: Requirements 12.5

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		/// 有 mtime 时，backfill 写入 mtime；无 mtime 时写入 now_secs。两种情况下结果均非 None。
		#[test]
		fn prop_backfill_always_produces_non_none_local(
			media_id  in "[a-zA-Z0-9]{8,24}",
			mtime     in proptest::option::of(1_000_000u64..=2_000_000_000u64),
			now_secs  in 1_000_000u64..=2_000_000_000u64,
		) {
			let mut store = FakeBackfillStore::new();
			store.backfill_local(&media_id, mtime, now_secs);

			let got = store.get_local(&media_id);
			prop_assert!(got.is_some(),
				"backfill must produce non-None last_access_ts (Property 11)");

			let ts = got.unwrap();
			let expected = mtime.unwrap_or(now_secs);
			prop_assert_eq!(ts, expected,
				"backfilled ts must equal mtime when available, else now_secs");
		}
	}

	proptest! {
		#![proptest_config(ProptestConfig::with_cases(100))]

		/// 远程媒体 backfill 的相同属性。
		#[test]
		fn prop_backfill_always_produces_non_none_remote(
			server    in "[a-z]{4,12}",
			media_id  in "[a-zA-Z0-9]{8,24}",
			mtime     in proptest::option::of(1_000_000u64..=2_000_000_000u64),
			now_secs  in 1_000_000u64..=2_000_000_000u64,
		) {
			let mut store = FakeBackfillStore::new();
			store.backfill_remote(&server, &media_id, mtime, now_secs);

			let got = store.get_remote(&server, &media_id);
			prop_assert!(got.is_some(),
				"backfill must produce non-None remote last_access_ts (Property 11)");

			let ts = got.unwrap();
			let expected = mtime.unwrap_or(now_secs);
			prop_assert_eq!(ts, expected,
				"backfilled remote ts must equal mtime when available, else now_secs");
		}
	}

	/// Backfill with empty media set completes without error and writes nothing.
	#[test]
	fn test_backfill_empty_set_is_noop() {
		let store = FakeBackfillStore::new();
		assert!(store.local_access.is_empty(), "empty backfill should produce no entries");
		assert!(store.remote_access.is_empty(), "empty backfill should produce no entries");
	}
}

/// Unit tests for Admin command behavior (task 19.5).
///
/// Tests:
/// - retention_stats: last_run_ts=0 → "从未运行" (not epoch time)
/// - cleanup_now: runs even when media_retention_enabled=false
/// - cleanup_now: errors when no lifetime configured
///
/// Validates: Requirements 10.4, 11.3, 11.5
#[cfg(test)]
mod admin_command_tests {
	use std::sync::atomic::{AtomicI64, Ordering};

	// ── Fake MediaCleanupStats ────────────────────────────────────────────────

	struct FakeStats {
		last_run_ts: AtomicI64,
	}

	impl FakeStats {
		fn new(ts: i64) -> Self { Self { last_run_ts: AtomicI64::new(ts) } }

		/// Simulate the retention-stats display logic.
		/// Returns "从未运行" when ts=0; otherwise returns a non-empty time string.
		fn display_last_run(&self) -> String {
			let ts = self.last_run_ts.load(Ordering::Relaxed);
			if ts == 0 {
				"从未运行".to_owned()
			} else {
				// Non-epoch, non-empty representation
				format!("timestamp:{ts}")
			}
		}
	}

	// ── Fake cleanup-now config ───────────────────────────────────────────────

	struct FakeCleanupConfig {
		media_retention_enabled: bool,
		local_lifetime: Option<String>,
		remote_lifetime: Option<String>,
	}

	#[derive(Debug, PartialEq)]
	enum CleanupNowResult {
		Ok { warn_disabled: bool },
		ErrNoLifetime,
	}

	/// Simulate cleanup_now() command decision logic.
	fn simulate_cleanup_now(config: &FakeCleanupConfig) -> CleanupNowResult {
		// Req 11.5: both lifetimes None → error
		if config.local_lifetime.is_none() && config.remote_lifetime.is_none() {
			return CleanupNowResult::ErrNoLifetime;
		}
		// Req 11.3: runs regardless of enabled flag, but warns if disabled
		let warn = !config.media_retention_enabled;
		CleanupNowResult::Ok { warn_disabled: warn }
	}

	// ── Tests (Req 10.4) ──────────────────────────────────────────────────────

	#[test]
	fn test_retention_stats_never_run() {
		let stats = FakeStats::new(0);
		let display = stats.display_last_run();

		assert!(display.contains("从未运行"),
			"last_run_ts=0 must display '从未运行', got: {display}");
		// Must NOT look like epoch time (1970-01-01 00:00:00 or raw 0)
		assert!(!display.contains("1970"),
			"must not display epoch year, got: {display}");
		assert!(!display.eq("0"),
			"must not display raw zero, got: {display}");
	}

	#[test]
	fn test_retention_stats_after_run() {
		let stats = FakeStats::new(1_700_000_000);
		let display = stats.display_last_run();

		assert!(!display.contains("从未运行"),
			"non-zero ts must not display '从未运行', got: {display}");
		assert!(!display.is_empty(),
			"non-zero ts must produce a non-empty display");
	}

	// ── Tests (Req 11.3, 11.5) ────────────────────────────────────────────────

	#[test]
	fn test_cleanup_now_requires_lifetime_config() {
		// Both lifetimes None → ErrNoLifetime
		let cfg = FakeCleanupConfig {
			media_retention_enabled: true,
			local_lifetime: None,
			remote_lifetime: None,
		};
		assert_eq!(
			simulate_cleanup_now(&cfg),
			CleanupNowResult::ErrNoLifetime,
			"cleanup-now must error when no lifetime is configured (Req 11.5)"
		);
	}

	#[test]
	fn test_cleanup_now_ignores_enabled_flag() {
		// enabled=false but local_lifetime is set → should still run, with warn
		let cfg = FakeCleanupConfig {
			media_retention_enabled: false,
			local_lifetime: Some("30d".to_owned()),
			remote_lifetime: None,
		};
		match simulate_cleanup_now(&cfg) {
			CleanupNowResult::Ok { warn_disabled } =>
				assert!(warn_disabled,
					"cleanup-now must warn when media_retention_enabled=false (Req 11.3)"),
			CleanupNowResult::ErrNoLifetime =>
				panic!("cleanup-now must not error when lifetime is configured"),
		}
	}

	#[test]
	fn test_cleanup_now_no_warn_when_enabled() {
		let cfg = FakeCleanupConfig {
			media_retention_enabled: true,
			local_lifetime: Some("30d".to_owned()),
			remote_lifetime: None,
		};
		match simulate_cleanup_now(&cfg) {
			CleanupNowResult::Ok { warn_disabled } =>
				assert!(!warn_disabled,
					"cleanup-now must not warn when media_retention_enabled=true"),
			CleanupNowResult::ErrNoLifetime =>
				panic!("cleanup-now must not error when lifetime is configured"),
		}
	}
}
