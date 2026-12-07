//! Filesystem entries.
//!
//! A house node is named by its destination. `operation` selects what happens:
//!
//! | operation | source | meaning |
//! |-----------|--------|---------|
//! | symlink | fetch + source | link destination to source |
//! | copy | fetch + source | copy source to destination |
//! | write | content | write inline content |
//! | directory | — | ensure destination is a directory |
//! | remove | — | ensure destination is absent |
//!
//! `owner`, `group`, and `mode` adjust the result. `reload` runs after a
//! change. For symlinks, `owner` and `group` apply to the link itself.
//! `mode` is octal: use a string like `"0644"` or a KDL integer like `0o644`.
//! `replace #true` lets `write` replace a directory or `directory` replace a
//! file; without it those type changes are refused.
//!
//! ```kdl
//! "/etc/hostname" {
//!     operation "write"
//!     content "artix\n"
//!     mode "0644"
//!     owner "root"
//!     group "root"
//!     reload "hostname -F /etc/hostname"
//! }
//!
//! "/srv/data" {
//!     operation "directory"
//!     mode "0755"
//! }
//! ```
//!
//! Hash checks by kind:
//!
//! | fetch | operation | checks |
//! |-------|-----------|--------|
//! | local | symlink   | link target only |
//! | local | copy      | destination |
//! | web   | symlink   | downloaded blob |
//! | web   | copy      | blob and destination |

use std::error::Error;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use kdl::{KdlNode, KdlValue};

use crate::change::{Change, Plan, path_exists};
use crate::hash::{normalize_sha256, sha256_path};
use crate::ids;
use crate::kdl_util::string_field;
use crate::path::{absolute, data_dir, expand};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Symlink,
    Copy,
    Write,
    Directory,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    Local,
    Web,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Metadata {
    owner: Option<String>,
    group: Option<String>,
    mode: Option<u32>,
}

impl Metadata {
    fn is_empty(&self) -> bool {
        self.owner.is_none() && self.group.is_none() && self.mode.is_none()
    }
}

#[derive(Debug)]
pub struct Entry {
    pub destination: PathBuf,
    destination_is_dir: bool,
    operation: Operation,
    fetch: Option<Fetch>,
    source: Option<String>,
    local_source: Option<PathBuf>,
    content: Option<String>,
    sha256: Option<String>,
    metadata: Metadata,
    reload: Option<String>,
    replace: bool,
}

pub fn is_entry(node: &KdlNode) -> bool {
    node.get("operation").is_some()
        || node.children().is_some_and(|children| {
            children
                .nodes()
                .iter()
                .any(|child| child.name().value() == "operation")
        })
}

impl Entry {
    pub fn parse(node: &KdlNode, base: &Path) -> Result<Self, Box<dyn Error>> {
        let raw_destination = node.name().value();
        let operation = parse_operation(node, raw_destination)?;
        let metadata = parse_metadata(node, raw_destination, operation)?;
        let reload = string_field(node, "reload");
        let replace = bool_field(node, "replace");
        let destination_is_dir = raw_destination.ends_with('/');
        let destination = normalize_destination(raw_destination);

        if operation == Operation::Write && destination_is_dir {
            return Err(format!("{raw_destination}: write destination cannot end with '/'").into());
        }

        let mut fetch = None;
        let mut source = None;
        let mut local_source = None;
        let mut content = None;
        let mut sha256 = None;

        match operation {
            Operation::Symlink | Operation::Copy => {
                fetch = Some(parse_fetch(node, raw_destination)?);
                let source_value = string_field(node, "source")
                    .ok_or_else(|| format!("{raw_destination}: missing source"))?;

                if fetch == Some(Fetch::Local) {
                    let expanded = expand(&source_value);
                    local_source = Some(absolute(if expanded.is_absolute() {
                        expanded
                    } else {
                        base.join(expanded)
                    }));
                }

                source = Some(source_value);
                sha256 = string_field(node, "sha256sum").map(|value| normalize_sha256(&value));
            }
            Operation::Write => {
                content = Some(
                    string_field(node, "content")
                        .ok_or_else(|| format!("{raw_destination}: missing content"))?,
                );
            }
            Operation::Directory | Operation::Remove => {}
        }

        if operation != Operation::Write && string_field(node, "content").is_some() {
            return Err(format!("{raw_destination}: content is only valid for write").into());
        }

        if !matches!(operation, Operation::Symlink | Operation::Copy) {
            if string_field(node, "fetch").is_some() || string_field(node, "source").is_some() {
                return Err(format!(
                    "{raw_destination}: fetch and source are only valid for symlink and copy"
                )
                .into());
            }
            if string_field(node, "sha256sum").is_some() {
                return Err(format!(
                    "{raw_destination}: sha256sum is only valid for symlink and copy"
                )
                .into());
            }
        }

        Ok(Self {
            destination: absolute(expand(&destination)),
            destination_is_dir,
            operation,
            fetch,
            source,
            local_source,
            content,
            sha256,
            metadata,
            reload,
            replace,
        })
    }

    pub fn label(&self) -> String {
        self.destination.display().to_string()
    }

    pub fn plan(&self) -> Result<Plan, Box<dyn Error>> {
        let mut changes = match self.operation {
            Operation::Symlink => self.plan_symlink()?,
            Operation::Copy => self.plan_copy()?,
            Operation::Write => self.plan_write()?,
            Operation::Directory => self.plan_directory()?,
            Operation::Remove => self.plan_remove()?,
        };

        if !changes.is_empty() {
            if let Some(reload) = &self.reload {
                changes.push(Change::Run(reload.clone()));
            }
        }

        Ok(Plan {
            label: self.label(),
            changes,
        })
    }

    pub fn status(&self) -> Result<String, Box<dyn Error>> {
        let plan = self.plan()?;
        if plan.changes.is_empty() {
            return Ok("up to date".to_owned());
        }

        let descriptions: Vec<String> = plan
            .changes
            .iter()
            .map(Change::description)
            .collect();
        Ok(descriptions.join("; "))
    }

    fn plan_symlink(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        match self.fetch.ok_or_else(|| format!("{}: missing fetch", self.label()))? {
            Fetch::Local => self.plan_local_symlink(),
            Fetch::Web => self.plan_web_symlink(),
        }
    }

    fn plan_copy(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        match self.fetch.ok_or_else(|| format!("{}: missing fetch", self.label()))? {
            Fetch::Local => self.plan_local_copy(),
            Fetch::Web => self.plan_web_copy(),
        }
    }

    fn plan_local_symlink(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let source = self
            .local_source
            .as_ref()
            .ok_or_else(|| format!("{}: missing source", self.label()))?;
        if !path_exists(source) {
            return Err(format!("source does not exist: {}", source.display()).into());
        }

        let already_linked = fs::read_link(&self.destination)
            .map(|target| target == *source)
            .unwrap_or(false);

        if already_linked {
            return self.metadata_changes(&self.destination, false);
        }

        let mut changes = self.replace_with_symlink(source);
        changes.extend(self.metadata_changes(&self.destination, true)?);
        Ok(changes)
    }

    fn plan_web_symlink(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let expected = self.expected_hash()?;
        let blob = self.blob_path(expected, &url_filename(self.source()?));
        let mut changes = Vec::new();

        if !self.hash_matches(&blob, expected) {
            changes.push(self.fetch_change(self.source()?, blob.clone(), expected));
        }

        let already_linked = fs::read_link(&self.destination)
            .map(|target| target == blob)
            .unwrap_or(false);

        if already_linked {
            changes.extend(self.metadata_changes(&self.destination, false)?);
        } else {
            changes.extend(self.replace_with_symlink(&blob));
            changes.extend(self.metadata_changes(&self.destination, true)?);
        }

        Ok(changes)
    }

    fn plan_local_copy(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let source = self
            .local_source
            .as_ref()
            .ok_or_else(|| format!("{}: missing source", self.label()))?;
        if !path_exists(source) {
            return Err(format!("source does not exist: {}", source.display()).into());
        }

        let name = source
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("copy"));
        let target = self.copy_target(name);

        let matches = match &self.sha256 {
            Some(expected) => self.hash_matches(&target, expected),
            None => self.hashes_equal(source, &target),
        };
        if matches {
            return self.metadata_changes(&target, false);
        }

        let mut changes = self.replace_with_copy(source, target.clone());
        changes.extend(self.metadata_changes(&target, true)?);
        Ok(changes)
    }

    fn plan_web_copy(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let expected = self.expected_hash()?;
        let filename = url_filename(self.source()?);
        let blob = self.blob_path(expected, &filename);
        let target = self.copy_target(std::ffi::OsStr::new(&filename));

        if self.hash_matches(&target, expected) {
            return self.metadata_changes(&target, false);
        }

        let mut changes = Vec::new();
        if !self.hash_matches(&blob, expected) {
            changes.push(self.fetch_change(self.source()?, blob.clone(), expected));
        }
        changes.extend(self.replace_with_copy(&blob, target.clone()));
        changes.extend(self.metadata_changes(&target, true)?);
        Ok(changes)
    }

    fn plan_write(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let content = self
            .content
            .as_deref()
            .ok_or_else(|| format!("{}: missing content", self.label()))?;
        let existing = fs::symlink_metadata(&self.destination).ok();
        let existing_file = existing
            .as_ref()
            .filter(|metadata| metadata.file_type().is_file());
        let mut changes = Vec::new();

        if existing.as_ref().is_some_and(|metadata| metadata.is_dir()) {
            if !self.replace {
                return Err(format!("{}: destination is a directory", self.label()).into());
            }
            changes.push(Change::Remove(self.destination.clone()));
        }

        let content_matches = existing_file
            .and_then(|_| fs::read_to_string(&self.destination).ok())
            .is_some_and(|current| current == content);

        if content_matches {
            return self.metadata_changes(&self.destination, false);
        }

        let mode = self.metadata.mode.unwrap_or_else(|| {
            existing_file
                .map(|metadata| metadata.permissions().mode() & 0o7777)
                .unwrap_or(0o644)
        });
        let owner = self
            .metadata
            .owner
            .clone()
            .or_else(|| existing_file.map(|metadata| metadata.uid().to_string()));
        let group = self
            .metadata
            .group
            .clone()
            .or_else(|| existing_file.map(|metadata| metadata.gid().to_string()));

        changes.push(Change::Write {
            path: self.destination.clone(),
            content: content.to_owned(),
            mode,
            owner,
            group,
        });

        Ok(changes)
    }

    fn plan_directory(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        match fs::symlink_metadata(&self.destination) {
            Ok(metadata) if metadata.is_dir() => self.metadata_changes(&self.destination, false),
            Ok(_) if self.replace => {
                let mut changes = vec![Change::Remove(self.destination.clone())];
                changes.extend(self.new_directory_changes()?);
                Ok(changes)
            }
            Ok(_) => Err(format!(
                "{}: destination exists and is not a directory",
                self.label()
            )
            .into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.new_directory_changes()
            }
            Err(error) => Err(error.into()),
        }
    }

    fn new_directory_changes(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        let mut changes = vec![self.mkdir_change()];
        if self.metadata.mode.is_none() {
            changes.push(self.chmod_change(&self.destination, 0o755));
        }
        changes.extend(self.metadata_changes(&self.destination, true)?);
        Ok(changes)
    }

    fn mkdir_change(&self) -> Change {
        Change::Command {
            program: "mkdir".to_owned(),
            args: vec!["-p".to_owned(), self.destination.display().to_string()],
        }
    }

    fn plan_remove(&self) -> Result<Vec<Change>, Box<dyn Error>> {
        if path_exists(&self.destination) {
            Ok(vec![Change::Remove(self.destination.clone())])
        } else {
            Ok(Vec::new())
        }
    }

    fn metadata_changes(&self, path: &Path, force: bool) -> Result<Vec<Change>, Box<dyn Error>> {
        if self.metadata.is_empty() {
            return Ok(Vec::new());
        }

        let mut changes = Vec::new();

        if force {
            if let Some(mode) = self.metadata.mode {
                changes.push(self.chmod_change(path, mode));
            }
            if self.metadata.owner.is_some() || self.metadata.group.is_some() {
                changes.push(self.chown_change(path));
            }
            return Ok(changes);
        }

        let metadata = fs::symlink_metadata(path)?;

        if let Some(mode) = self.metadata.mode {
            if metadata.permissions().mode() & 0o7777 != mode {
                changes.push(self.chmod_change(path, mode));
            }
        }

        if self.metadata.owner.is_some() || self.metadata.group.is_some() {
            let owner_matches = match &self.metadata.owner {
                Some(owner) => ids::user_id(owner)
                    .map(|owner| owner == metadata.uid())
                    .unwrap_or(false),
                None => true,
            };
            let group_matches = match &self.metadata.group {
                Some(group) => ids::group_id(group)
                    .map(|group| group == metadata.gid())
                    .unwrap_or(false),
                None => true,
            };

            if !owner_matches || !group_matches {
                changes.push(self.chown_change(path));
            }
        }

        Ok(changes)
    }

    fn chmod_change(&self, path: &Path, mode: u32) -> Change {
        Change::Command {
            program: "chmod".to_owned(),
            args: vec![format!("{mode:04o}"), path.display().to_string()],
        }
    }

    fn chown_change(&self, path: &Path) -> Change {
        let spec = match (&self.metadata.owner, &self.metadata.group) {
            (Some(owner), Some(group)) => format!("{owner}:{group}"),
            (Some(owner), None) => owner.clone(),
            (None, Some(group)) => format!(":{group}"),
            (None, None) => unreachable!("metadata_changes checks owner and group"),
        };

        let mut args = Vec::new();
        if self.operation == Operation::Symlink {
            args.push("-h".to_owned());
        }
        args.push(spec);
        args.push(path.display().to_string());

        Change::Command {
            program: "chown".to_owned(),
            args,
        }
    }

    fn expected_hash(&self) -> Result<&str, Box<dyn Error>> {
        self.sha256
            .as_deref()
            .ok_or_else(|| format!("{}: web fetch needs sha256sum", self.label()).into())
    }

    fn source(&self) -> Result<&str, Box<dyn Error>> {
        match self.source.as_deref() {
            Some(source) => Ok(source),
            None => Err(format!("{}: missing source", self.label()).into()),
        }
    }

    fn hash_matches(&self, path: &Path, expected: &str) -> bool {
        sha256_path(path)
            .map(|actual| actual == expected)
            .unwrap_or(false)
    }

    fn hashes_equal(&self, left: &Path, right: &Path) -> bool {
        match (sha256_path(left), sha256_path(right)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
    }

    fn replace_with_symlink(&self, source: &Path) -> Vec<Change> {
        let mut changes = Vec::new();
        if path_exists(&self.destination) {
            changes.push(Change::Remove(self.destination.clone()));
        }
        changes.push(Change::Symlink {
            source: source.to_path_buf(),
            target: self.destination.clone(),
        });
        changes
    }

    fn replace_with_copy(&self, source: &Path, target: PathBuf) -> Vec<Change> {
        let mut changes = Vec::new();
        if path_exists(&target) {
            changes.push(Change::Remove(target.clone()));
        }
        changes.push(Change::Copy {
            source: source.to_path_buf(),
            target,
        });
        changes
    }

    fn fetch_change(&self, url: &str, to: PathBuf, sha256: &str) -> Change {
        Change::Fetch {
            url: url.to_owned(),
            to,
            sha256: sha256.to_owned(),
        }
    }

    fn copy_target(&self, source_name: &std::ffi::OsStr) -> PathBuf {
        if self.destination_is_dir || self.destination.is_dir() {
            self.destination.join(source_name)
        } else {
            self.destination.clone()
        }
    }

    fn blob_path(&self, sha256: &str, filename: &str) -> PathBuf {
        data_dir()
            .join("replkit")
            .join(sha256)
            .join(filename)
    }
}

fn normalize_destination(raw: &str) -> String {
    if raw == "/" {
        return "/".to_owned();
    }

    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_operation(node: &KdlNode, label: &str) -> Result<Operation, Box<dyn Error>> {
    match string_field(node, "operation").as_deref() {
        Some("symlink") => Ok(Operation::Symlink),
        Some("copy") => Ok(Operation::Copy),
        Some("write") => Ok(Operation::Write),
        Some("directory") => Ok(Operation::Directory),
        Some("remove") => Ok(Operation::Remove),
        Some(other) => Err(format!("{label}: unknown operation \"{other}\"").into()),
        None => Err(format!("{label}: missing operation").into()),
    }
}

fn parse_fetch(node: &KdlNode, label: &str) -> Result<Fetch, Box<dyn Error>> {
    match string_field(node, "fetch").as_deref() {
        Some("local") => Ok(Fetch::Local),
        Some("web") => Ok(Fetch::Web),
        Some(other) => Err(format!("{label}: unknown fetch \"{other}\"").into()),
        None => Err(format!("{label}: missing fetch").into()),
    }
}

fn bool_field(node: &KdlNode, name: &str) -> bool {
    if let Some(value) = node.get(name) {
        return value.as_bool().unwrap_or_else(|| value.as_string() == Some("true"));
    }

    let Some(child) = node.children().and_then(|children| children.get(name)) else {
        return false;
    };

    match child.entries().first() {
        Some(entry) => entry
            .value()
            .as_bool()
            .unwrap_or_else(|| entry.value().as_string() == Some("true")),
        None => true,
    }
}

fn parse_metadata(
    node: &KdlNode,
    label: &str,
    operation: Operation,
) -> Result<Metadata, Box<dyn Error>> {
    let owner = id_field(node, "owner");
    let group = id_field(node, "group");
    let mode = mode_field(node, label)?;

    if operation == Operation::Remove && (owner.is_some() || group.is_some() || mode.is_some()) {
        return Err(format!("{label}: remove cannot set owner, group, or mode").into());
    }

    if operation == Operation::Symlink && mode.is_some() {
        return Err(format!("{label}: symlink cannot set mode").into());
    }

    Ok(Metadata { owner, group, mode })
}

fn id_field(node: &KdlNode, name: &str) -> Option<String> {
    if let Some(value) = node.get(name) {
        if let Some(string) = value.as_string() {
            return Some(string.to_owned());
        }
        if let Some(integer) = value.as_integer() {
            return Some(integer.to_string());
        }
    }

    node.children()
        .and_then(|children| children.get(name))
        .and_then(|child| child.entries().first())
        .and_then(|entry| {
            entry
                .value()
                .as_string()
                .map(str::to_owned)
                .or_else(|| entry.value().as_integer().map(|id| id.to_string()))
        })
}

fn mode_field(node: &KdlNode, label: &str) -> Result<Option<u32>, Box<dyn Error>> {
    if let Some(value) = node.get("mode") {
        return Ok(Some(mode_value(value, label)?));
    }

    let Some(child) = node.children().and_then(|children| children.get("mode")) else {
        return Ok(None);
    };
    let Some(entry) = child.entries().first() else {
        return Err(format!("{label}: mode needs a value").into());
    };

    Ok(Some(mode_value(entry.value(), label)?))
}

fn mode_value(value: &KdlValue, label: &str) -> Result<u32, Box<dyn Error>> {
    let mode = if let Some(integer) = value.as_integer() {
        u32::try_from(integer).map_err(|_| format!("{label}: mode is out of range"))?
    } else if let Some(string) = value.as_string() {
        parse_octal_mode(string).ok_or_else(|| format!("{label}: invalid mode {string:?}"))?
    } else {
        return Err(format!("{label}: mode must be an integer or string").into());
    };

    if mode > 0o7777 {
        return Err(format!("{label}: mode is out of range").into());
    }

    Ok(mode)
}

fn parse_octal_mode(text: &str) -> Option<u32> {
    let text = text.trim();
    let text = text.strip_prefix("0o").unwrap_or(text);
    u32::from_str_radix(text, 8).ok()
}

fn url_filename(url: &str) -> String {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    if without_query.ends_with('/') {
        return "download".to_owned();
    }

    without_query
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "download".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "replkit-house-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn parse_entry(text: &str, base: &Path) -> Entry {
        let document: kdl::KdlDocument = text.parse().unwrap();
        Entry::parse(document.nodes().first().unwrap(), base).unwrap()
    }

    fn parse_error(text: &str) -> bool {
        let document: kdl::KdlDocument = text.parse().unwrap();
        Entry::parse(document.nodes().first().unwrap(), Path::new(".")).is_err()
    }

    #[test]
    fn parses_operation_and_source() {
        let entry = parse_entry(
            r#"
            "~/.config/thing" {
                operation "symlink"
                fetch "local"
                source "./dotfiles/thing"
            }
            "#,
            Path::new("/tmp/base"),
        );

        assert_eq!(entry.operation, Operation::Symlink);
        assert_eq!(entry.fetch, Some(Fetch::Local));
        assert_eq!(
            entry.local_source.as_deref(),
            Some(Path::new("/tmp/base/dotfiles/thing"))
        );
    }

    #[test]
    fn plans_a_symlink_for_a_local_source() {
        let dir = temp_dir("symlink");
        let source = dir.join("source");
        let destination = dir.join("destination");
        fs::write(&source, "hello").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "symlink"
                    fetch "local"
                    source "{}"
                }}
                "#,
                destination.display(),
                source.display()
            ),
            Path::new("."),
        );

        let plan = entry.plan().unwrap();
        assert_eq!(
            plan.changes,
            [Change::Symlink {
                source,
                target: destination
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_a_matching_local_copy() {
        let dir = temp_dir("copy");
        let source = dir.join("source.txt");
        let destination = dir.join("destination.txt");
        fs::write(&source, "hello").unwrap();
        fs::write(&destination, "hello").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "copy"
                    fetch "local"
                    source "{}"
                }}
                "#,
                destination.display(),
                source.display()
            ),
            Path::new("."),
        );

        assert!(entry.plan().unwrap().changes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_a_matching_web_copy_without_downloading() {
        let dir = temp_dir("web-copy");
        let destination = dir.join("wallpaper.png");
        fs::write(&destination, "image").unwrap();
        let hash = sha256_path(&destination).unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "copy"
                    fetch "web"
                    source "https://example.com/wallpaper.png"
                    sha256sum "{}"
                }}
                "#,
                destination.display(),
                hash
            ),
            Path::new("."),
        );

        assert!(entry.plan().unwrap().changes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writes_inline_content() {
        let dir = temp_dir("write");
        let path = dir.join("hostname");

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "artix\n"
                    mode "0644"
                    owner "0"
                    group "0"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [Change::Write {
                path: path.clone(),
                content: "artix\n".to_owned(),
                mode: 0o644,
                owner: Some("0".to_owned()),
                group: Some("0".to_owned()),
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_identical_inline_content() {
        let dir = temp_dir("write-same");
        let path = dir.join("hostname");
        fs::write(&path, "artix\n").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "artix\n"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert!(entry.plan().unwrap().changes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preserves_existing_metadata_when_content_changes() {
        let dir = temp_dir("write-preserve");
        let path = dir.join("file");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::metadata(&path).unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "new"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [Change::Write {
                path: path.clone(),
                content: "new".to_owned(),
                mode: 0o600,
                owner: Some(metadata.uid().to_string()),
                group: Some(metadata.gid().to_string()),
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn updates_metadata_without_rewriting_content() {
        let dir = temp_dir("write-mode");
        let path = dir.join("file");
        fs::write(&path, "same").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "same"
                    mode "0644"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [Change::Command {
                program: "chmod".to_owned(),
                args: vec!["0644".to_owned(), path.display().to_string()],
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changes_owner_and_group() {
        let dir = temp_dir("write-owner");
        let path = dir.join("file");
        fs::write(&path, "same").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let owner = metadata.uid().wrapping_add(1);
        let group = metadata.gid().wrapping_add(1);

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "same"
                    owner "{owner}"
                    group "{group}"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [Change::Command {
                program: "chown".to_owned(),
                args: vec![
                    format!("{owner}:{group}"),
                    path.display().to_string()
                ],
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn defers_unknown_owner_names_to_execution() {
        let dir = temp_dir("write-unknown-owner");
        let path = dir.join("file");
        fs::write(&path, "same").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "same"
                    owner "replkit_missing_user"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [Change::Command {
                program: "chown".to_owned(),
                args: vec![
                    "replkit_missing_user".to_owned(),
                    path.display().to_string()
                ],
            }]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_a_directory() {
        let dir = temp_dir("directory");
        let path = dir.join("data");

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "directory"
                    mode "0755"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [
                Change::Command {
                    program: "mkdir".to_owned(),
                    args: vec!["-p".to_owned(), path.display().to_string()],
                },
                Change::Command {
                    program: "chmod".to_owned(),
                    args: vec!["0755".to_owned(), path.display().to_string()],
                },
            ]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn defaults_a_new_directory_to_0755() {
        let dir = temp_dir("directory-default");
        let path = dir.join("data");

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "directory"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [
                Change::Command {
                    program: "mkdir".to_owned(),
                    args: vec!["-p".to_owned(), path.display().to_string()],
                },
                Change::Command {
                    program: "chmod".to_owned(),
                    args: vec!["0755".to_owned(), path.display().to_string()],
                },
            ]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_an_existing_directory_with_matching_metadata() {
        let dir = temp_dir("directory-same");
        let path = dir.join("data");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "directory"
                    mode "0755"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert!(entry.plan().unwrap().changes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_a_directory_over_a_file() {
        let dir = temp_dir("directory-file");
        let path = dir.join("data");
        fs::write(&path, "file").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "directory"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert!(entry.plan().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removes_a_path() {
        let dir = temp_dir("remove");
        let path = dir.join("old");
        fs::write(&path, "old").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "remove"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(entry.plan().unwrap().changes, [Change::Remove(path.clone())]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaves_a_missing_remove_path_alone() {
        let dir = temp_dir("remove-missing");
        let path = dir.join("missing");

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "remove"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert!(entry.plan().unwrap().changes.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_a_file_with_a_directory() {
        let dir = temp_dir("directory-replace");
        let path = dir.join("data");
        fs::write(&path, "file").unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "directory"
                    replace #true
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [
                Change::Remove(path.clone()),
                Change::Command {
                    program: "mkdir".to_owned(),
                    args: vec!["-p".to_owned(), path.display().to_string()],
                },
                Change::Command {
                    program: "chmod".to_owned(),
                    args: vec!["0755".to_owned(), path.display().to_string()],
                },
            ]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_a_directory_with_a_file() {
        let dir = temp_dir("write-replace");
        let path = dir.join("data");
        fs::create_dir(&path).unwrap();

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "file"
                    replace "true"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [
                Change::Remove(path.clone()),
                Change::Write {
                    path: path.clone(),
                    content: "file".to_owned(),
                    mode: 0o644,
                    owner: None,
                    group: None,
                },
            ]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reload_runs_only_after_a_change() {
        let dir = temp_dir("reload");
        let path = dir.join("file");

        let entry = parse_entry(
            &format!(
                r#"
                "{}" {{
                    operation "write"
                    content "new"
                    reload "echo reloaded"
                }}
                "#,
                path.display()
            ),
            Path::new("."),
        );

        assert_eq!(
            entry.plan().unwrap().changes,
            [
                Change::Write {
                    path: path.clone(),
                    content: "new".to_owned(),
                    mode: 0o644,
                    owner: None,
                    group: None,
                },
                Change::Run("echo reloaded".to_owned()),
            ]
        );

        fs::write(&path, "new").unwrap();
        assert!(entry.plan().unwrap().changes.is_empty());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_trailing_slashes() {
        let entry = parse_entry(
            r#"
            "/tmp/a/" {
                operation "remove"
            }
            "#,
            Path::new("."),
        );

        assert_eq!(entry.destination, PathBuf::from("/tmp/a"));
        assert!(entry.destination_is_dir);
    }

    #[test]
    fn parses_owner_and_group_as_integers() {        let entry = parse_entry(
            r#"
            "/tmp/a" {
                operation "write"
                content "x"
                owner 0
                group 0
            }
            "#,
            Path::new("."),
        );

        assert_eq!(entry.metadata.owner.as_deref(), Some("0"));
        assert_eq!(entry.metadata.group.as_deref(), Some("0"));
    }

    #[test]
    fn rejects_invalid_combinations() {
        assert!(parse_error(
            r#"
            "/tmp/a" {
                operation "write"
            }
            "#
        ));
        assert!(parse_error(
            r#"
            "/tmp/a" {
                operation "write"
                content "x"
                source "/tmp/b"
            }
            "#
        ));
        assert!(parse_error(
            r#"
            "/tmp/a" {
                operation "symlink"
                fetch "local"
                source "/tmp/b"
                mode "0644"
            }
            "#
        ));
        assert!(parse_error(
            r#"
            "/tmp/a" {
                operation "remove"
                mode "0644"
            }
            "#
        ));
        assert!(parse_error(
            r#"
            "/tmp/a" {
                operation "copy"
                fetch "local"
                source "/tmp/b"
                content "x"
            }
            "#
        ));
    }

    #[test]
    fn recognizes_an_operation_property() {
        let document: kdl::KdlDocument = r#""/tmp/a" operation="remove""#.parse().unwrap();
        let node = document.nodes().first().unwrap();

        assert!(is_entry(node));
        assert_eq!(
            Entry::parse(node, Path::new(".")).unwrap().operation,
            Operation::Remove
        );
    }

    #[test]
    fn parses_the_shipped_house_kdl() {
        let document: kdl::KdlDocument = include_str!("../house.kdl").parse().unwrap();
        let entries: Vec<Entry> = document
            .nodes()
            .iter()
            .filter(|node| is_entry(node))
            .map(|node| Entry::parse(node, Path::new(".")).unwrap())
            .collect();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].operation, Operation::Symlink);
        assert_eq!(entries[0].fetch, Some(Fetch::Local));
        assert_eq!(entries[1].operation, Operation::Copy);
        assert_eq!(entries[1].fetch, Some(Fetch::Web));
    }

    #[test]
    fn reads_a_filename_from_a_url() {
        assert_eq!(
            url_filename("https://example.com/a/b/wallpaper.png?size=large"),
            "wallpaper.png"
        );
        assert_eq!(url_filename("https://example.com/dir/"), "download");
    }
}
