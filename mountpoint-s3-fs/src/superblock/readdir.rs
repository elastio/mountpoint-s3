//! Utilities for implementing the `readdir` operation on a directory inode.
//!
//! `readdir` is conceptually simple ("just call ListObjectsV2") but has some subtleties that make
//! it complicated:
//!
//! 1. It's possible for a directory to contain both a subdirectory and a file of the same name, in
//!    which case we should implement shadowing in the right way where possible.
//! 2. A directory can also contain local files/subdirectories, which we want to have appear in the
//!    readdir stream, but be shadowed by remote files/subdirectories.
//! 3. ListObjectsV2 returns common prefixes including the trailing '/', which messes up ordering
//!    of entries in the readdir stream. For example, `a-/` < `a/`, but `a-` > `a` in lexicographic
//!    order, so we need to re-sort the common prefixes rather than just streaming them directly.
//!    The common prefix `a/` can also come on a later page than the object `a`.
//! 4. We want to do large ListObjectsV2 calls (i.e. with a large page size), but `readdir` calls
//!    typically are much smaller, so we need to hold onto ListObjectsV2 results for a while. But we
//!    don't want them to expire while we're holding onto them.
//! 5. FUSE's `readdir` design makes it hard to know in advance exactly how many entries we'll be
//!    able to return in a single request (fixed-size buffer but names are variable size), so we
//!    need to be able to "peek" the next entry in the stream in case it won't fit.
//!
//! This module tries to decouple each of these requirements by building a hierarchy of iterators
//! to implement the `readdir` stream:
//!
//! * [ReaddirHandle] is the top-level iterator, and the only public struct in this module. Its
//!   results can be directly returned to `readdir`. It takes results from [ReaddirIter] and creates
//!   inodes for them, achieving point 4. It also has a [ReaddirHandle::readd] method to handle
//!   point 5.
//! * [ReaddirIter] is an iterator over [ReaddirEntry]s, which are entries that may not yet have
//!   inodes created for them.
//!   Addressing point 2, [ReaddirIter] merges together entries from two sources:
//!   remotely from S3 using [RemoteIter] and locally from a snapshot of the parent's local children.
//!   While merging, [ReaddirIter] makes a best effort to deduplicate entries returned to address point 1.
//!   Notably, the [unordered] implementation does not address duplicate remote entries
//!   as reported in [#725](https://github.com/awslabs/mountpoint-s3/issues/725).
//!   [ReaddirIter] itself delegates to two different iterator implementations,
//!   depending on if the S3 implementation returns ordered or unordered list results.
//! * [RemoteIter] is an iterator over [ReaddirEntry]s returned by paginated calls to ListObjectsV2.
//!   Rather than directly streaming the entries out of the list call, it collects them in memory
//!   and re-sorts them to handle point 3. Under raw key names, it also finds the common prefix
//!   `a/` of an object `a` at the end of a page before a later page lists it.
//! * A collection or iterator of [ReaddirEntry]s is built up and used by [ReaddirIter],
//!   representing the local children of the directory.
//!   These children are listed only once, at the start of the readdir operation, and so are a
//!   snapshot in time of the directory.

use super::names::{self, ChildName};
use super::{InodeKindData, LookedUpInode, RemoteLookup, SuperblockInner};
use crate::metablock::{InodeError, InodeKind, InodeNo, InodeStat};
use crate::superblock::ValidName;
use crate::sync::atomic::{AtomicI64, Ordering};
use crate::sync::{AsyncMutex, Mutex, RwLock};
use mountpoint_s3_client::ObjectClient;
use mountpoint_s3_client::types::{HeadObjectParams, HeadObjectResult, ListObjectsResult, RestoreStatus};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::sync::Arc;
use time::OffsetDateTime;
use tracing::{error, trace, warn};

/// Handle for an inflight directory listing
#[derive(Debug)]
pub struct ReaddirHandle {
    dir_ino: InodeNo,
    parent_ino: InodeNo,
    iter: AsyncMutex<ReaddirIter>,
    readded: Mutex<Option<LookedUpInode>>,
}

impl ReaddirHandle {
    pub(super) fn new<OC: ObjectClient + Send + Sync>(
        inner: &SuperblockInner<OC>,
        dir_ino: InodeNo,
        parent_ino: InodeNo,
        full_path: String,
        page_size: usize,
    ) -> Result<Self, InodeError> {
        let local_entries = {
            let inode = inner.get(dir_ino)?;
            let kind_data = &inode.get_inode_state()?.kind_data;
            let local_files = match kind_data {
                InodeKindData::File { .. } => return Err(InodeError::NotADirectory(inode.err())),
                InodeKindData::Directory { writing_children, .. } => writing_children.iter().map(|ino| {
                    let inode = inner.get(*ino)?;
                    let locked_inode = inode.get_inode_state()?;
                    let stat = locked_inode.stat.clone();
                    let write_status = locked_inode.write_status;
                    drop(locked_inode);
                    Ok(ReaddirEntry::LocalInode {
                        lookup: LookedUpInode {
                            inode,
                            stat,
                            path: inner.s3_path.clone(),
                            write_status,
                        },
                    })
                }),
            };

            match local_files.collect::<Result<Vec<_>, _>>() {
                Ok(mut new_results) => {
                    new_results.sort();
                    new_results
                }
                Err(e) => {
                    error!(error=?e, "readdir failed listing local files");
                    return Err(e);
                }
            }
        };

        let iter = if inner.config.s3_personality.is_list_ordered() {
            ReaddirIter::ordered(
                &inner.s3_path.bucket,
                &full_path,
                page_size,
                local_entries.into(),
                inner.versioned_objects.clone(),
                inner.config.rawkey_names,
            )
        } else {
            ReaddirIter::unordered(
                &inner.s3_path.bucket,
                &full_path,
                page_size,
                local_entries.into(),
                inner.versioned_objects.clone(),
            )
        };

        Ok(Self {
            dir_ino,
            parent_ino,
            iter: AsyncMutex::new(iter),
            readded: Default::default(),
        })
    }

    /// Return the next inode for the directory stream. If the stream is finished, returns
    /// `Ok(None)`. Does not increment the lookup count of the returned inodes: the caller
    /// is responsible for calling [`remember()`] if required.
    pub(super) async fn next<OC: ObjectClient + Send + Sync>(
        &self,
        inner: &SuperblockInner<OC>,
    ) -> Result<Option<LookedUpInode>, InodeError> {
        if let Some(readded) = self.readded.lock().unwrap().take() {
            return Ok(Some(readded));
        }

        // Loop because the next entry from the [ReaddirIter] may be hidden from the file system,
        // if it has an invalid name.
        loop {
            let next = {
                let mut iter = self.iter.lock().await;
                iter.next(&inner.client).await?
            };

            let Some(next) = next else {
                return Ok(None);
            };

            let name = if inner.config.rawkey_names {
                if next.is_folder_marker() {
                    trace!("{} is a folder marker and will be hidden", next.description());
                    continue;
                }
                next.rawkey_name()
            } else {
                Some(Cow::Borrowed(next.name()))
            };

            let Some(name) = name.as_deref().and_then(|name| ValidName::parse_str(name).ok()) else {
                // Short-circuit the update if we know it'll fail because the name is invalid
                warn!("{} has an invalid name and will be unavailable", next.description());
                continue;
            };

            let name = ChildName {
                name,
                component: next.name(),
            };
            let lookup = self.lookup_from_entry(inner, &next, name)?;
            return Ok(Some(lookup));
        }
    }

    /// Re-add an entry to the front of the queue if the consumer wasn't able to use it
    pub fn readd(&self, entry: LookedUpInode) {
        let old = self.readded.lock().unwrap().replace(entry);
        assert!(old.is_none(), "cannot readd more than one entry");
    }

    /// Return the inode number of the parent directory of this directory handle
    pub fn parent(&self) -> InodeNo {
        self.parent_ino
    }

    /// Process a ReaddirEntry and return the final LookedUpInode result.
    fn lookup_from_entry<OC: ObjectClient + Send + Sync>(
        &self,
        inner: &SuperblockInner<OC>,
        entry: &ReaddirEntry,
        name: ChildName,
    ) -> Result<LookedUpInode, InodeError> {
        let remote_lookup = match entry {
            ReaddirEntry::LocalInode { lookup } => {
                return Ok(lookup.clone());
            }
            ReaddirEntry::RemotePrefix { .. } => {
                let stat = InodeStat::for_directory(inner.mount_time, inner.config.cache_config.dir_ttl);
                RemoteLookup {
                    stat,
                    kind: InodeKind::Directory,
                }
            }
            ReaddirEntry::RemoteObject {
                size,
                last_modified,
                etag,
                storage_class,
                restore_status,
                version_id,
                ..
            } => {
                let stat = InodeStat::for_file(
                    *size as usize,
                    *last_modified,
                    Some(etag.as_str().into()),
                    storage_class.as_deref(),
                    *restore_status,
                    inner.config.cache_config.file_ttl,
                    version_id.as_ref().map(|v| v.clone().into_boxed_str()),
                );
                RemoteLookup {
                    stat,
                    kind: InodeKind::File,
                }
            }
        };

        // Remote entry, update the superblock.
        inner.update_from_remote(self.dir_ino, name, Some(remote_lookup))
    }
}

/// A single entry in a readdir stream. Remote entries have not yet been converted to inodes -- that
/// should be done lazily by the consumer of the entry.
#[derive(Debug, Clone)]
enum ReaddirEntry {
    RemotePrefix {
        name: String,
    },
    RemoteObject {
        /// Last component of the S3 Key.
        name: String,
        /// S3 Key for this object.
        full_key: String,
        /// Size of this object in bytes.
        size: u64,
        /// The time this object was last modified.
        last_modified: OffsetDateTime,
        /// Storage class for this object. Optional because this information may not be available when
        /// [ReaddirEntry] is loaded from disk.
        storage_class: Option<String>,
        /// Objects in flexible retrieval storage classes (such as GLACIER and DEEP_ARCHIVE) are only
        /// accessible after restoration.
        restore_status: Option<RestoreStatus>,
        /// Entity tag of this object.
        etag: String,
        /// Optional version ID of this S3 object.
        /// Will be [None] if versioning is not enabled for the bucket or the most recent version is used.
        version_id: Option<String>,

        /// True when a remote directory of the same name shadows this object.
        shadowed: bool,
    },
    LocalInode {
        lookup: LookedUpInode,
    },
}

// This looks a little silly but makes the [Ord] implementation for [ReaddirEntry] a bunch clearer
#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
enum ReaddirEntryKind {
    RemotePrefix,
    RemoteObject,
    LocalInode,
}

impl ReaddirEntry {
    fn name(&self) -> &str {
        match self {
            Self::RemotePrefix { name } => name,
            Self::RemoteObject { name, .. } => name,
            Self::LocalInode { lookup } => lookup.inode.name(),
        }
    }

    fn kind(&self) -> ReaddirEntryKind {
        match self {
            Self::RemotePrefix { .. } => ReaddirEntryKind::RemotePrefix,
            Self::RemoteObject { .. } => ReaddirEntryKind::RemoteObject,
            Self::LocalInode { .. } => ReaddirEntryKind::LocalInode,
        }
    }

    /// The name of this entry in the file system under raw key names.
    /// Returns [None] when no valid file name can refer to the entry.
    fn rawkey_name(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::RemotePrefix { name } => names::rawkey_name(name, InodeKind::Directory, false),
            Self::RemoteObject { name, shadowed, .. } => names::rawkey_name(name, InodeKind::File, *shadowed),
            Self::LocalInode { lookup } => Some(Cow::Borrowed(lookup.inode.name())),
        }
    }

    fn is_folder_marker(&self) -> bool {
        match self {
            Self::RemoteObject { full_key, size, .. } => names::is_folder_marker(full_key, *size),
            Self::RemotePrefix { .. } | Self::LocalInode { .. } => false,
        }
    }

    /// How to describe this entry in an error message
    fn description(&self) -> String {
        match self {
            Self::RemotePrefix { name } => {
                format!("directory '{name}'")
            }
            Self::RemoteObject {
                name,
                full_key,
                version_id,
                ..
            } => {
                format!("file '{name}' (full key {full_key:?}, version id {version_id:?})")
            }
            Self::LocalInode { lookup } => {
                let kind = match lookup.inode.kind() {
                    InodeKind::Directory => "directory",
                    InodeKind::File => "file",
                };
                format!("local {} '{}'", kind, lookup.inode.name())
            }
        }
    }
}

impl PartialEq for ReaddirEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name() && self.kind() == other.kind()
    }
}

impl Eq for ReaddirEntry {}

impl PartialOrd for ReaddirEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

// We sort readdir entries by name, and then by kind. So if two entries have the same name, a remote
// directory sorts before a remote object, which sorts before a local entry.
impl Ord for ReaddirEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name()
            .cmp(other.name())
            .then_with(|| self.kind().cmp(&other.kind()))
    }
}

/// Iterator over [ReaddirEntry] items, which are entries that may not yet have inodes created for them.
///
/// This iterator delegates to one of two iterators,
/// depending on if the S3 implementation returns ordered results or not.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum ReaddirIter {
    Ordered(ordered::ReaddirIter),
    Unordered(unordered::ReaddirIter),
}

impl ReaddirIter {
    fn ordered(
        bucket: &str,
        full_path: &str,
        page_size: usize,
        local_entries: VecDeque<ReaddirEntry>,
        versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,
        rawkey_names: bool,
    ) -> Self {
        Self::Ordered(ordered::ReaddirIter::new(
            bucket,
            full_path,
            page_size,
            local_entries,
            versioned_objects,
            rawkey_names,
        ))
    }

    fn unordered(
        bucket: &str,
        full_path: &str,
        page_size: usize,
        local_entries: VecDeque<ReaddirEntry>,
        versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,
    ) -> Self {
        Self::Unordered(unordered::ReaddirIter::new(
            bucket,
            full_path,
            page_size,
            local_entries,
            versioned_objects,
        ))
    }

    async fn next(&mut self, client: &impl ObjectClient) -> Result<Option<ReaddirEntry>, InodeError> {
        match self {
            Self::Ordered(iter) => iter.next(client).await,
            Self::Unordered(iter) => iter.next(client).await,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RemoteIterState {
    /// Next ListObjects call should use this continuation token
    InProgress(Option<String>),
    /// No more ListObjects calls to make
    Finished,
}

/// An iterator over [ReaddirEntry]s returned by paginated ListObjects calls to S3.
/// This iterator combines directories (common prefixes) and files (objects) into a single stream.
///
/// If the S3 implementation returns ordered results, this iterator will re-sort the stream to
/// account for common prefixes not being in lexicographic order (see the module comment).
#[derive(Debug)]
struct RemoteIter {
    /// Prepared entries in order to be returned by the iterator.
    entries: VecDeque<ReaddirEntry>,

    /// Listed pages whose entries are not prepared yet. A page stays here until its entries are
    /// ready, so that a failed preparation can try the same page again.
    pages: VecDeque<ListObjectsResult>,
    bucket: String,
    /// S3 prefix for the [RemoteIter], used when listing objects in S3.
    full_path: String,
    /// The maximum number of keys to be returned by a single S3 ListObjectsV2 request.
    page_size: usize,
    state: RemoteIterState,
    /// Does the S3 implementation return ordered results?
    ordered: bool,
    versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,

    /// Move the directory `<name>/` of an object `<name>` at the end of a page into that page,
    /// so that the directory sorts right before the object.
    pull_directories: bool,

    /// Names of the directories moved into an earlier page. The listing skips their common prefixes.
    pulled_directories: HashSet<String>,
}

impl RemoteIter {
    fn new(
        bucket: &str,
        full_path: &str,
        page_size: usize,
        ordered: bool,
        versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,
        pull_directories: bool,
    ) -> Self {
        Self {
            entries: VecDeque::new(),
            pages: VecDeque::new(),
            bucket: bucket.to_owned(),
            full_path: full_path.to_owned(),
            page_size,
            state: RemoteIterState::InProgress(None),
            ordered,
            versioned_objects,
            pull_directories,
            pulled_directories: HashSet::new(),
        }
    }

    async fn next(&mut self, client: &impl ObjectClient) -> Result<Option<ReaddirEntry>, InodeError> {
        // A page can have no entries left, for example when it lists only a directory that an
        // earlier page took.
        while self.entries.is_empty() {
            if self.pages.is_empty() && !self.list_page(client).await? {
                trace!(self=?self as *const _, prefix=?self.full_path, "remote iter finished");
                return Ok(None);
            }
            self.prepare_page(client).await?;
        }

        Ok(self.entries.pop_front())
    }

    /// List the next page into `pages`. Returns `false` when no page is left.
    async fn list_page(&mut self, client: &impl ObjectClient) -> Result<bool, InodeError> {
        let RemoteIterState::InProgress(continuation_token) = &self.state else {
            return Ok(false);
        };

        trace!(self=?self as *const _, prefix=?self.full_path, ?continuation_token, "continuing remote iter");

        let page = client
            .list_objects(
                &self.bucket,
                continuation_token.as_deref(),
                "/",
                self.page_size,
                self.full_path.as_str(),
            )
            .await
            .map_err(|e| InodeError::client_error(e, "ListObjectsV2 failed", &self.bucket, &self.full_path))?;

        self.state = match &page.next_continuation_token {
            Some(token) => RemoteIterState::InProgress(Some(token.clone())),
            None => RemoteIterState::Finished,
        };
        self.pages.push_back(page);
        Ok(true)
    }

    /// Prepare the entries of the first page in `pages`.
    async fn prepare_page(&mut self, client: &impl ObjectClient) -> Result<(), InodeError> {
        // `ListObjectsV2` returns metadata only for latest versions of objects, so if a version
        // id is specified we need to make a separate `HeadObject` call to get the correct metadata.
        let mut versioned_heads = HashMap::new();
        for (index, object_info) in self.pages[0].objects.iter().enumerate() {
            let version = self
                .versioned_objects
                .read()
                .unwrap()
                .get(object_info.key.as_str())
                .cloned();
            if let Some(version) = version {
                let head = client
                    .head_object(&self.bucket, &object_info.key, Some(&version), &HeadObjectParams::new())
                    .await
                    .map_err(|e| {
                        InodeError::client_error(
                            e,
                            "HeadObject failed for versioned object",
                            &self.bucket,
                            &object_info.key,
                        )
                    })?;
                versioned_heads.insert(index, head);
            }
        }

        let later_directories = if self.pull_directories {
            self.find_later_directories(client).await?
        } else {
            Vec::new()
        };

        // Nothing fails from here on, so the page can leave `pages`.
        let page = self.pages.pop_front().expect("the page to prepare is listed");

        let prefixes = page
            .common_prefixes
            .into_iter()
            .map(|prefix| ReaddirEntry::RemotePrefix {
                name: prefix[self.full_path.len()..prefix.len() - 1].to_owned(),
            })
            .filter(|prefix| !self.pulled_directories.remove(prefix.name()))
            .collect::<Vec<_>>();

        self.pulled_directories.extend(later_directories.iter().cloned());
        let later_directories = later_directories
            .into_iter()
            .map(|name| ReaddirEntry::RemotePrefix { name });

        let objects = page.objects.into_iter().enumerate().map(|(index, object_info)| {
            let name = object_info.key[self.full_path.len()..].to_owned();
            match versioned_heads.remove(&index) {
                Some(HeadObjectResult {
                    size,
                    last_modified,
                    etag,
                    storage_class,
                    restore_status,
                    version_id,
                    ..
                }) => ReaddirEntry::RemoteObject {
                    name,
                    full_key: object_info.key,
                    size,
                    last_modified,
                    storage_class,
                    restore_status,
                    etag: etag.into_inner(),
                    version_id,
                    shadowed: false,
                },
                None => ReaddirEntry::RemoteObject {
                    name,
                    full_key: object_info.key,
                    size: object_info.size,
                    last_modified: object_info.last_modified,
                    storage_class: object_info.storage_class,
                    restore_status: object_info.restore_status,
                    etag: object_info.etag,
                    version_id: None,
                    shadowed: false,
                },
            }
        });

        if self.ordered {
            // ListObjectsV2 results are sorted, so ideally we'd just merge-sort the two streams.
            // But `prefixes` isn't quite in sorted order any more because we trimmed off the
            // trailing `/` from the names. There's still probably a less naive way to do this sort,
            // but this should be good enough.
            let mut new_entries = prefixes;
            new_entries.extend(later_directories);
            new_entries.extend(objects);
            new_entries.sort();

            self.entries.extend(new_entries);
        } else {
            self.entries.extend(prefixes);
            self.entries.extend(later_directories);
            self.entries.extend(objects);
        }

        Ok(())
    }

    /// Find the names of the directories `<name>/` of the objects `<name>` of the first page in
    /// `pages` that a later page lists.
    async fn find_later_directories(&mut self, client: &impl ObjectClient) -> Result<Vec<String>, InodeError> {
        let page = &self.pages[0];
        if page.next_continuation_token.is_none() {
            return Ok(Vec::new());
        }
        let Some(last_key) = page_last_key(page) else {
            return Ok(Vec::new());
        };
        let candidates = page
            .objects
            .iter()
            .filter(|object| directory_sorts_after(&object.key, last_key))
            .map(|object| object.key.clone())
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        if self.pages.len() < 2 {
            self.list_page(client).await?;
        }
        let next_page = &self.pages[1];
        let next_last_key = page_last_key(next_page);

        let mut directories = Vec::new();
        for key in candidates {
            let directory = format!("{key}/");
            let exists = if next_page.common_prefixes.binary_search(&directory).is_ok() {
                true
            } else if next_page.next_continuation_token.is_none()
                || next_last_key.is_some_and(|next_last_key| next_last_key >= directory.as_str())
            {
                false
            } else {
                // The next page ends before the directory. Ask S3 for the directory alone.
                let result = client
                    .list_objects(&self.bucket, None, "/", 1, &directory)
                    .await
                    .map_err(|e| InodeError::client_error(e, "ListObjectsV2 failed", &self.bucket, &directory))?;
                !result.objects.is_empty() || !result.common_prefixes.is_empty()
            };
            if exists {
                directories.push(key[self.full_path.len()..].to_owned());
            }
        }
        Ok(directories)
    }
}

/// The greatest key of a page of an ordered listing. Each key of a later page sorts after it.
fn page_last_key(page: &ListObjectsResult) -> Option<&str> {
    let object = page.objects.last().map(|object| object.key.as_str());
    let prefix = page.common_prefixes.last().map(String::as_str);
    object.max(prefix)
}

/// Does the directory `<key>/` sort after `last_key`, while `key` does not?
///
/// It does only when `key` is a prefix of `last_key` and the byte after that prefix is absent or
/// sorts before `/`.
fn directory_sorts_after(key: &str, last_key: &str) -> bool {
    last_key
        .strip_prefix(key)
        .is_some_and(|rest| rest.bytes().next().is_none_or(|byte| byte < b'/'))
}

/// Iterator implementation for S3 implementations that provide lexicographically ordered LIST.
///
/// See [self::ReaddirIter] for exact behavior differences.
mod ordered {
    use super::*;

    /// An iterator over [ReaddirEntry]s for a directory. This merges iterators of remote and local
    /// [ReaddirEntry]s, returning them in name order, and filtering out entries that are shadowed by
    /// other entries of the same name.
    #[derive(Debug)]
    pub struct ReaddirIter {
        remote: RemoteIter,
        local: LocalIter,
        next_remote: Option<ReaddirEntry>,
        next_local: Option<ReaddirEntry>,
        last_entry: Option<ReaddirEntry>,

        /// Return objects shadowed by a remote directory of the same name, marked as shadowed.
        rawkey_names: bool,
    }

    impl ReaddirIter {
        pub(super) fn new(
            bucket: &str,
            full_path: &str,
            page_size: usize,
            local_entries: VecDeque<ReaddirEntry>,
            versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,
            rawkey_names: bool,
        ) -> Self {
            Self {
                remote: RemoteIter::new(bucket, full_path, page_size, true, versioned_objects, rawkey_names),
                local: LocalIter::new(local_entries),
                next_remote: None,
                next_local: None,
                last_entry: None,
                rawkey_names,
            }
        }

        /// Return the next [ReaddirEntry] for the directory stream. If the stream is finished, returns
        /// `Ok(None)`.
        pub(super) async fn next(&mut self, client: &impl ObjectClient) -> Result<Option<ReaddirEntry>, InodeError> {
            // The only reason to go around this loop more than once is if the next entry to return is
            // a duplicate, in which case it's skipped.
            loop {
                // First refill the peeks at the next entries on each iterator
                if self.next_remote.is_none() {
                    self.next_remote = self.remote.next(client).await?;
                }
                if self.next_local.is_none() {
                    self.next_local = self.local.next();
                }

                // Merge-sort the two iterators, preferring the remote iterator if the two entries are
                // equal (i.e. have the same name)
                let next = match (&self.next_remote, &self.next_local) {
                    (Some(remote), Some(local)) => {
                        if remote <= local {
                            self.next_remote.take()
                        } else {
                            self.next_local.take()
                        }
                    }
                    (Some(_), None) => self.next_remote.take(),
                    (None, _) => self.next_local.take(),
                };

                // Deduplicate the entry we want to return
                match (next, &self.last_entry) {
                    (Some(mut entry), Some(last_entry)) => {
                        if last_entry.name() == entry.name() {
                            if self.rawkey_names
                                && let ReaddirEntry::RemoteObject { shadowed, .. } = &mut entry
                                && let ReaddirEntry::RemotePrefix { .. } = last_entry
                            {
                                *shadowed = true;
                            } else {
                                warn!(
                                    "{} is omitted because another {} exist with the same name",
                                    entry.description(),
                                    last_entry.description(),
                                );
                                continue;
                            }
                        }
                        self.last_entry = Some(entry.clone());
                        return Ok(Some(entry));
                    }
                    (Some(entry), None) => {
                        self.last_entry = Some(entry.clone());
                        return Ok(Some(entry));
                    }
                    _ => return Ok(None),
                }
            }
        }
    }

    /// An iterator over local [ReaddirEntry]s listed from a directory at the start of a [ReaddirHandle]
    #[derive(Debug)]
    struct LocalIter {
        entries: VecDeque<ReaddirEntry>,
    }

    impl LocalIter {
        fn new(entries: VecDeque<ReaddirEntry>) -> Self {
            Self { entries }
        }

        fn next(&mut self) -> Option<ReaddirEntry> {
            self.entries.pop_front()
        }
    }
}

/// Iterator implementation for S3 implementations that do not provide lexicographically ordered
/// LIST (i.e., S3 Express One Zone).
///
/// See [self::ReaddirIter] for exact behavior differences.
mod unordered {
    use std::collections::HashMap;

    use super::*;

    /// An iterator over [ReaddirEntry]s for a directory, where the remote entries are not available
    /// in order. This implementation returns all the remote entries first, and then returns the
    /// local entries that have not been shadowed.
    #[derive(Debug)]
    pub struct ReaddirIter {
        remote: RemoteIter,
        /// Local entries to be returned.
        /// Entries may be removed from this collection if entries of the same name are returned by [Self::remote].
        local: HashMap<String, ReaddirEntry>,
        /// Queue of local entries to be returned, prepared based on the contents of [Self::local].
        local_iter: VecDeque<ReaddirEntry>,
    }

    impl ReaddirIter {
        pub(super) fn new(
            bucket: &str,
            full_path: &str,
            page_size: usize,
            local_entries: VecDeque<ReaddirEntry>,
            versioned_objects: Arc<RwLock<HashMap<Box<str>, Box<str>>>>,
        ) -> Self {
            let local_map = local_entries
                .into_iter()
                .map(|entry| {
                    let ReaddirEntry::LocalInode { lookup } = &entry else {
                        unreachable!("local entries are always LocalInode");
                    };
                    (lookup.inode.name().to_owned(), entry)
                })
                .collect::<HashMap<_, _>>();

            Self {
                remote: RemoteIter::new(bucket, full_path, page_size, false, versioned_objects, false),
                local: local_map,
                local_iter: VecDeque::new(),
            }
        }

        /// Return the next [ReaddirEntry] for the directory stream. If the stream is finished, returns
        /// `Ok(None)`.
        pub(super) async fn next(&mut self, client: &impl ObjectClient) -> Result<Option<ReaddirEntry>, InodeError> {
            if let Some(remote) = self.remote.next(client).await? {
                self.local.remove(remote.name());
                return Ok(Some(remote));
            }

            if !self.local.is_empty() {
                self.local_iter.extend(self.local.drain().map(|(_, entry)| entry));
            }

            Ok(self.local_iter.pop_front())
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirectoryEntryReaddir {
    pub lookup: LookedUpInode,
    pub offset: i64,
    pub name: OsString,
    pub generation: u64,
}

#[derive(Debug)]
pub struct DirHandle {
    #[allow(unused)]
    ino: InodeNo,
    pub handle: AsyncMutex<ReaddirHandle>,
    offset: AtomicI64,
    pub last_response: AsyncMutex<Option<(i64, Vec<DirectoryEntryReaddir>)>>,
}

impl DirHandle {
    pub fn new(ino: InodeNo, readdir_handle: ReaddirHandle) -> Self {
        Self {
            ino,
            handle: AsyncMutex::new(readdir_handle),
            offset: AtomicI64::new(0),
            last_response: AsyncMutex::new(None),
        }
    }
    pub fn offset(&self) -> i64 {
        self.offset.load(Ordering::SeqCst)
    }

    pub fn next_offset(&self) {
        self.offset.fetch_add(1, Ordering::SeqCst);
    }

    pub fn rewind_offset(&self) {
        self.offset.store(0, Ordering::SeqCst);
    }
}
#[cfg(test)]
mod tests {
    use crate::fs::{FUSE_ROOT_INODE, OpenFlags};
    use crate::metablock::{AddDirEntryResult, InodeKind, Metablock};
    use crate::s3::{Bucket, S3Path};
    use crate::superblock::Superblock;
    use crate::sync::Arc;
    use mountpoint_s3_client::error::{ListObjectsError, ObjectClientError};
    use mountpoint_s3_client::failure_client::{CountdownFailureConfig, countdown_failure_client};
    use mountpoint_s3_client::mock_client::{MockClient, MockObject};
    use mountpoint_s3_client::types::ETag;

    use super::{ReaddirEntryKind, RemoteIter};

    /// Verifies that `readdir` gracefully skips local inodes that are no longer tracked
    /// in the parent’s `writing_children`.  
    /// Creates a file, obtains a readdir handle, finishes writing the file (removing it
    /// from `writing_children`), then uses the handle.  
    /// The test passes if `readdir` completes successfully without panicking, even if the
    /// entry is not returned.
    #[tokio::test]
    async fn test_readdir_race_condition() {
        let bucket = Bucket::new("test-bucket").unwrap();
        let client = Arc::new(MockClient::config().bucket(bucket.to_string()).build());
        let superblock = Superblock::new(
            client.clone(),
            S3Path::new(bucket, Default::default()),
            Default::default(),
        );

        let filename = "test_file.txt";
        let write_file_handle = 1;

        let lookup = superblock
            .create(FUSE_ROOT_INODE, filename.as_ref(), InodeKind::File)
            .await
            .expect("Create failed");

        superblock
            .open_handle(
                lookup.ino(),
                write_file_handle,
                &Default::default(),
                OpenFlags::O_WRONLY,
            )
            .await
            .expect("Start writing failed");

        let readdir_handle = superblock
            .new_readdir_handle(FUSE_ROOT_INODE)
            .await
            .expect("Failed to create readdir handle");

        superblock
            .finish_writing(lookup.ino(), None, write_file_handle)
            .await
            .expect("Finish writing failed");

        superblock
            .readdir(
                FUSE_ROOT_INODE,
                readdir_handle,
                0,
                false,
                Box::new(|_, _, _, _| AddDirEntryResult::EntryAdded),
            )
            .await
            .expect("Readdir failed");
    }

    #[tokio::test]
    async fn test_remote_iter_retries_failed_pages() {
        let client = MockClient::config().bucket("test-bucket").build();
        for key in ["a", "a-x", "a/b", "b", "c"] {
            client.add_object(key, MockObject::constant(1, 1, ETag::for_tests()));
        }
        // The 2nd and the 5th calls list the page after a page that ends in `a` and `a-x`, to find
        // their directories. The 3rd page lists only `a/`, which the 1st page takes.
        let list_failures = [2, 5]
            .into_iter()
            .map(|call| (call, ObjectClientError::ServiceError(ListObjectsError::NoSuchBucket)))
            .collect();
        let client = countdown_failure_client(
            client,
            CountdownFailureConfig {
                list_failures,
                ..Default::default()
            },
        );
        let mut iter = RemoteIter::new("test-bucket", "", 1, true, Default::default(), true);

        let mut entries = Vec::new();
        let mut failures = 0;
        loop {
            match iter.next(&client).await {
                Ok(Some(entry)) => entries.push((entry.name().to_owned(), entry.kind())),
                Ok(None) => break,
                Err(_) => failures += 1,
            }
        }

        assert_eq!(failures, 2);
        assert_eq!(
            entries,
            [
                ("a".to_owned(), ReaddirEntryKind::RemotePrefix),
                ("a".to_owned(), ReaddirEntryKind::RemoteObject),
                ("a-x".to_owned(), ReaddirEntryKind::RemoteObject),
                ("b".to_owned(), ReaddirEntryKind::RemoteObject),
                ("c".to_owned(), ReaddirEntryKind::RemoteObject),
            ]
        );
    }
}
