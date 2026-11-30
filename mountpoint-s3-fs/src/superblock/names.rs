//! Mapping between file names and the S3 key components they refer to.
//!
//! By default, a file name is the same as its key component. Keys whose component is not a valid
//! file name, and objects shadowed by a directory of the same name, are hidden.
//!
//! With raw key names, a key component keeps its name when the name is a valid file name, no
//! directory of the same name shadows it, and it does not start with `_rawkey-`. Otherwise its
//! name is `_rawkey-dir-<component>` for a directory or `_rawkey-file-<component>` for a file,
//! with the component unchanged. A lookup of such a name strips the prefix, and the prefix decides
//! the kind of the entry.

use std::borrow::Cow;

use crate::metablock::{InodeKind, NAME_MAX, ValidName};

const RAWKEY_PREFIX: &str = "_rawkey-";
const RAWKEY_DIR_PREFIX: &str = "_rawkey-dir-";
const RAWKEY_FILE_PREFIX: &str = "_rawkey-file-";

/// The name of a child of a directory.
#[derive(Debug, Clone, Copy)]
pub struct ChildName<'a> {
    /// Name in the file system.
    pub name: ValidName<'a>,

    /// Last component of the S3 key.
    pub component: &'a str,
}

impl<'a> From<ValidName<'a>> for ChildName<'a> {
    fn from(name: ValidName<'a>) -> Self {
        Self {
            name,
            component: name.as_str(),
        }
    }
}

/// The S3 key component and the kind that a file name refers to.
#[derive(Debug, Clone, Copy)]
pub struct NameTarget<'a> {
    /// Last component of the S3 key.
    pub component: &'a str,

    /// Kind of the entry. [None] when S3 decides it: a directory shadows a file of the same name.
    pub kind: Option<InodeKind>,
}

impl<'a> NameTarget<'a> {
    /// Resolve a file name to the key component it refers to.
    ///
    /// Returns [None] for a name that refers to no key: under raw key names, a name with the
    /// reserved prefix and no kind after it.
    pub fn resolve(name: ValidName<'a>, rawkey_names: bool) -> Option<Self> {
        let plain = Self {
            component: name.as_str(),
            kind: None,
        };
        if !rawkey_names {
            return Some(plain);
        }
        if let Some(component) = name.as_str().strip_prefix(RAWKEY_DIR_PREFIX) {
            return Some(Self {
                component,
                kind: Some(InodeKind::Directory),
            });
        }
        if let Some(component) = name.as_str().strip_prefix(RAWKEY_FILE_PREFIX) {
            return Some(Self {
                component,
                kind: Some(InodeKind::File),
            });
        }
        if name.starts_with(RAWKEY_PREFIX) {
            return None;
        }
        Some(plain)
    }
}

/// Whether an object is a folder marker: a zero-byte object with a key that ends in `/`. The S3
/// and GCS consoles create such objects for folders. Folder markers have no name.
pub fn is_folder_marker(key: &str, size: u64) -> bool {
    size == 0 && key.ends_with('/')
}

/// The file name of a key component under raw key names.
///
/// `shadowed` is true for an object that a directory of the same name shadows.
/// Returns [None] when no valid file name can refer to the component.
pub fn rawkey_name(component: &str, kind: InodeKind, shadowed: bool) -> Option<Cow<'_, str>> {
    if !shadowed && !component.starts_with(RAWKEY_PREFIX) && ValidName::parse_str(component).is_ok() {
        return Some(Cow::Borrowed(component));
    }
    let prefix = match kind {
        InodeKind::Directory => RAWKEY_DIR_PREFIX,
        InodeKind::File => RAWKEY_FILE_PREFIX,
    };
    let name = format!("{prefix}{component}");
    (name.len() <= NAME_MAX && ValidName::parse_str(&name).is_ok()).then_some(Cow::Owned(name))
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case("a", InodeKind::File, false, Some("a"); "plain file")]
    #[test_case("a", InodeKind::Directory, false, Some("a"); "plain directory")]
    #[test_case("", InodeKind::Directory, false, Some("_rawkey-dir-"); "empty directory component")]
    #[test_case("", InodeKind::File, false, Some("_rawkey-file-"); "empty file component")]
    #[test_case(".", InodeKind::Directory, false, Some("_rawkey-dir-."); "dot")]
    #[test_case("..", InodeKind::Directory, false, Some("_rawkey-dir-.."); "dot dot")]
    #[test_case("shadow", InodeKind::File, true, Some("_rawkey-file-shadow"); "shadowed file")]
    #[test_case("_rawkey-x", InodeKind::File, false, Some("_rawkey-file-_rawkey-x"); "reserved file")]
    #[test_case("_rawkey-x", InodeKind::Directory, false, Some("_rawkey-dir-_rawkey-x"); "reserved directory")]
    #[test_case("a\0b", InodeKind::File, false, None; "nul")]
    fn test_rawkey_name(component: &str, kind: InodeKind, shadowed: bool, expected: Option<&str>) {
        assert_eq!(rawkey_name(component, kind, shadowed).as_deref(), expected);
    }

    #[test]
    fn test_rawkey_name_length() {
        let longest = "a".repeat(NAME_MAX - RAWKEY_FILE_PREFIX.len());
        let name = rawkey_name(&longest, InodeKind::File, true).expect("name fits in NAME_MAX");
        assert_eq!(name.len(), NAME_MAX);

        let too_long = "a".repeat(NAME_MAX - RAWKEY_FILE_PREFIX.len() + 1);
        assert_eq!(rawkey_name(&too_long, InodeKind::File, true), None);
    }

    #[test_case("a", true, Some(("a", None)); "plain")]
    #[test_case("_rawkey-dir-", true, Some(("", Some(InodeKind::Directory))); "empty directory")]
    #[test_case("_rawkey-dir-..", true, Some(("..", Some(InodeKind::Directory))); "dot dot directory")]
    #[test_case("_rawkey-file-shadow", true, Some(("shadow", Some(InodeKind::File))); "file")]
    #[test_case("_rawkey-file-_rawkey-x", true, Some(("_rawkey-x", Some(InodeKind::File))); "reserved file")]
    #[test_case("_rawkey-x", true, None; "reserved prefix without kind")]
    #[test_case("_rawkey-x", false, Some(("_rawkey-x", None)); "reserved prefix with raw key names off")]
    #[test_case("_rawkey-file-a", false, Some(("_rawkey-file-a", None)); "raw file name with raw key names off")]
    fn test_resolve(name: &str, rawkey_names: bool, expected: Option<(&str, Option<InodeKind>)>) {
        let name = ValidName::parse_str(name).unwrap();
        let target = NameTarget::resolve(name, rawkey_names);
        assert_eq!(target.map(|target| (target.component, target.kind)), expected);
    }
}
