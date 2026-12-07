//! User accounts.
//!
//! A `users` section declares accounts. Unlike units, accounts have no
//! `install`/`remove` commands: replkit compares the declaration with
//! `/etc/passwd` and `/etc/group` and runs `useradd`/`usermod` itself.
//!
//! ```kdl
//! users {
//!     alice {
//!         shell "/usr/bin/zsh"
//!         groups "wheel" "audio" "video"
//!         home "true"
//!     }
//! }
//! ```
//!
//! `shell`, `uid`, `comment`, and `primary_group` are only changed when
//! declared. `groups` is the full supplementary group set when pruning is on
//! (the default); with `--no-prune` only missing groups are added. `home` may
//! be `"true"` (ensure the account's home directory exists), `"false"` (do not
//! manage it), or a path. Accounts are never deleted automatically.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use kdl::KdlNode;

use crate::change::{Change, Plan};
use crate::kdl_util::string_field;
use crate::path::{absolute, expand};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Home {
    /// Ensure the account's home directory exists.
    Ensure,
    /// Move the account to this home directory.
    Path(PathBuf),
    /// Leave the home directory alone.
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub shell: Option<String>,
    pub groups: Vec<String>,
    pub home: Home,
    pub uid: Option<u32>,
    pub comment: Option<String>,
    pub primary_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub primary_group: String,
    pub comment: String,
    pub home: PathBuf,
    pub shell: String,
    pub groups: Vec<String>,
}

pub fn is_section(node: &KdlNode) -> bool {
    node.name().value() == "users"
}

pub fn parse_section(node: &KdlNode) -> Result<Vec<User>, Box<dyn Error>> {
    let Some(children) = node.children() else {
        return Ok(Vec::new());
    };

    children.nodes().iter().map(User::parse).collect()
}

impl User {
    pub fn parse(node: &KdlNode) -> Result<Self, Box<dyn Error>> {
        let name = node.name().value().to_owned();
        validate_name(&name, "user")?;

        let groups = parse_groups(node);
        for group in &groups {
            validate_name(group, "group")?;
        }

        let primary_group = string_field(node, "primary_group");
        if let Some(group) = &primary_group {
            validate_name(group, "group")?;
        }

        let uid = integer_field(node, "uid")
            .map(|uid| u32::try_from(uid))
            .transpose()
            .map_err(|_| format!("{name}: uid must be a non-negative integer"))?;

        Ok(Self {
            name,
            shell: string_field(node, "shell"),
            groups,
            home: parse_home(node),
            uid,
            comment: string_field(node, "comment"),
            primary_group,
        })
    }

    pub fn label(&self) -> String {
        format!("users/{}", self.name)
    }

    pub fn plan(&self, current: Option<&Account>, remove_extra: bool) -> Plan {
        let changes = match current {
            Some(account) => self.update_changes(account, remove_extra),
            None => vec![self.create_change()],
        };

        Plan {
            label: self.label(),
            changes,
        }
    }

    pub fn status(&self, current: Option<&Account>) -> String {
        let plan = self.plan(current, true);
        if plan.changes.is_empty() {
            return "up to date".to_owned();
        }

        plan.changes
            .iter()
            .map(Change::description)
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn create_change(&self) -> Change {
        let mut args = Vec::new();

        match &self.home {
            Home::Ensure => args.push("-m".to_owned()),
            Home::Path(path) => {
                args.push("-m".to_owned());
                args.push("-d".to_owned());
                args.push(path.display().to_string());
            }
            Home::Skip => args.push("-M".to_owned()),
        }

        if let Some(shell) = &self.shell {
            args.push("-s".to_owned());
            args.push(shell.clone());
        }
        if !self.groups.is_empty() {
            args.push("-G".to_owned());
            args.push(self.groups.join(","));
        }
        if let Some(uid) = self.uid {
            args.push("-u".to_owned());
            args.push(uid.to_string());
        }
        if let Some(comment) = &self.comment {
            args.push("-c".to_owned());
            args.push(comment.clone());
        }
        if let Some(group) = &self.primary_group {
            args.push("-g".to_owned());
            args.push(group.clone());
        }

        args.push("--".to_owned());
        args.push(self.name.clone());
        command("useradd", args)
    }

    fn update_changes(&self, account: &Account, remove_extra: bool) -> Vec<Change> {
        let mut changes = Vec::new();

        if let Some(shell) = &self.shell {
            if shell != &account.shell {
                changes.push(usermod(&self.name, &["-s", shell]));
            }
        }
        if let Some(uid) = self.uid {
            if uid != account.uid {
                changes.push(usermod(&self.name, &["-u", &uid.to_string()]));
            }
        }
        if let Some(comment) = &self.comment {
            if comment != &account.comment {
                changes.push(usermod(&self.name, &["-c", comment]));
            }
        }
        if let Some(group) = &self.primary_group {
            if group != &account.primary_group {
                changes.push(usermod(&self.name, &["-g", group]));
            }
        }

        match &self.home {
            Home::Ensure => {
                if !is_directory(&account.home) {
                    changes.push(create_home(&self.name, &account.primary_group, &account.home));
                }
            }
            Home::Path(path) => {
                if &account.home != path {
                    changes.push(usermod(
                        &self.name,
                        &["-d", &path.display().to_string(), "-m"],
                    ));
                } else if !is_directory(path) {
                    changes.push(create_home(&self.name, &account.primary_group, path));
                }
            }
            Home::Skip => {}
        }

        let current: BTreeSet<&str> = account.groups.iter().map(String::as_str).collect();
        let desired: BTreeSet<&str> = self.groups.iter().map(String::as_str).collect();
        let missing: Vec<&str> = desired.difference(&current).copied().collect();
        let extra: Vec<&str> = current.difference(&desired).copied().collect();

        if remove_extra {
            if !missing.is_empty() || !extra.is_empty() {
                changes.push(usermod(&self.name, &["-G", &self.groups.join(",")]));
            }
        } else if !missing.is_empty() {
            changes.push(usermod(&self.name, &["-aG", &missing.join(",")]));
        }

        changes
    }
}

pub fn read_accounts() -> Result<Vec<Account>, Box<dyn Error>> {
    let passwd = fs::read_to_string("/etc/passwd")?;
    let group = fs::read_to_string("/etc/group")?;
    Ok(parse_accounts(&passwd, &group))
}

pub fn parse_accounts(passwd: &str, group: &str) -> Vec<Account> {
    let groups = parse_group(group);

    parse_passwd(passwd)
        .into_iter()
        .map(|entry| {
            let primary_group = groups
                .iter()
                .find(|group| group.gid == entry.gid)
                .map(|group| group.name.clone())
                .unwrap_or_else(|| entry.gid.to_string());
            let supplementary = groups
                .iter()
                .filter(|group| group.gid != entry.gid)
                .filter(|group| group.members.iter().any(|member| member == &entry.name))
                .map(|group| group.name.clone())
                .collect();

            Account {
                name: entry.name,
                uid: entry.uid,
                gid: entry.gid,
                primary_group,
                comment: entry.comment,
                home: entry.home,
                shell: entry.shell,
                groups: supplementary,
            }
        })
        .collect()
}

fn parse_home(node: &KdlNode) -> Home {
    let property = node.get("home");
    let child = node.children().and_then(|children| children.get("home"));

    if let Some(value) = property {
        return home_value(value.as_bool(), value.as_string());
    }

    let Some(child) = child else {
        return Home::Skip;
    };

    match child.entries().first() {
        Some(entry) => home_value(entry.value().as_bool(), entry.value().as_string()),
        None => Home::Ensure,
    }
}

fn home_value(boolean: Option<bool>, path: Option<&str>) -> Home {
    match (boolean, path) {
        (Some(false), _) | (None, Some("false")) => Home::Skip,
        (None, Some(path)) if path != "true" => Home::Path(absolute(expand(path))),
        _ => Home::Ensure,
    }
}

fn parse_groups(node: &KdlNode) -> Vec<String> {
    let mut groups = Vec::new();

    if let Some(value) = node.get("groups").and_then(|value| value.as_string()) {
        groups.push(value.to_owned());
    }

    if let Some(child) = node.children().and_then(|children| children.get("groups")) {
        if let Some(children) = child.children() {
            groups.extend(
                children
                    .nodes()
                    .iter()
                    .map(|node| node.name().value().to_owned()),
            );
        } else {
            groups.extend(
                child
                    .entries()
                    .iter()
                    .filter_map(|entry| entry.value().as_string())
                    .map(str::to_owned),
            );
        }
    }

    groups
}

fn integer_field(node: &KdlNode, name: &str) -> Option<i128> {
    if let Some(value) = node.get(name).and_then(|value| value.as_integer()) {
        return Some(value);
    }

    node.children()
        .and_then(|children| children.get(name))
        .and_then(|child| {
            child
                .entries()
                .iter()
                .find_map(|entry| entry.value().as_integer())
        })
}

fn validate_name(name: &str, kind: &str) -> Result<(), Box<dyn Error>> {
    let invalid = name.is_empty()
        || name.starts_with('-')
        || name.contains([':', '/', ',', '\0'])
        || name.chars().any(char::is_whitespace);

    if invalid {
        return Err(format!("invalid {kind} name: {name:?}").into());
    }

    Ok(())
}

fn is_directory(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

fn create_home(name: &str, group: &str, path: &Path) -> Change {
    command(
        "install",
        vec![
            "-d".to_owned(),
            "-m".to_owned(),
            "755".to_owned(),
            "-o".to_owned(),
            name.to_owned(),
            "-g".to_owned(),
            group.to_owned(),
            path.display().to_string(),
        ],
    )
}

fn usermod(name: &str, args: &[&str]) -> Change {
    let mut command_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    command_args.push("--".to_owned());
    command_args.push(name.to_owned());
    command("usermod", command_args)
}

fn command(program: &str, args: Vec<String>) -> Change {
    Change::Command {
        program: program.to_owned(),
        args,
    }
}

struct PasswdEntry {
    name: String,
    uid: u32,
    gid: u32,
    comment: String,
    home: PathBuf,
    shell: String,
}

fn parse_passwd(text: &str) -> Vec<PasswdEntry> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }

            let mut fields = line.split(':');
            let name = fields.next()?.to_owned();
            fields.next()?;
            let uid = fields.next()?.parse().ok()?;
            let gid = fields.next()?.parse().ok()?;
            let comment = fields.next()?.to_owned();
            let home = PathBuf::from(fields.next()?);
            let shell = fields.next()?.to_owned();

            Some(PasswdEntry {
                name,
                uid,
                gid,
                comment,
                home,
                shell,
            })
        })
        .collect()
}

struct GroupEntry {
    name: String,
    gid: u32,
    members: Vec<String>,
}

fn parse_group(text: &str) -> Vec<GroupEntry> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }

            let mut fields = line.split(':');
            let name = fields.next()?.to_owned();
            fields.next()?;
            let gid = fields.next()?.parse().ok()?;
            let members = fields
                .next()
                .unwrap_or("")
                .split(',')
                .filter(|member| !member.is_empty())
                .map(str::to_owned)
                .collect();

            Some(GroupEntry {
                name,
                gid,
                members,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kdl::KdlDocument;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "replkit-users-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn parse_user(text: &str) -> User {
        let document: KdlDocument = text.parse().unwrap();
        let users = document.nodes().first().unwrap();
        let user = users.children().unwrap().nodes().first().unwrap();
        User::parse(user).unwrap()
    }

    fn account(name: &str) -> Account {
        Account {
            name: name.to_owned(),
            uid: 1000,
            gid: 1000,
            primary_group: name.to_owned(),
            comment: String::new(),
            home: PathBuf::from(format!("/home/{name}")),
            shell: "/bin/bash".to_owned(),
            groups: Vec::new(),
        }
    }

    #[test]
    fn parses_the_core_example() {
        let user = parse_user(
            r#"
            users {
                alice {
                    shell "/usr/bin/zsh"
                    groups "wheel" "audio" "video"
                    home "true"
                }
            }
            "#,
        );

        assert_eq!(user.name, "alice");
        assert_eq!(user.shell.as_deref(), Some("/usr/bin/zsh"));
        assert_eq!(user.groups, ["wheel", "audio", "video"]);
        assert_eq!(user.home, Home::Ensure);
        assert_eq!(user.uid, None);
    }

    #[test]
    fn parses_optional_fields_and_group_children() {
        let user = parse_user(
            r#"
            users {
                bob {
                    shell "/bin/bash"
                    groups {
                        wheel
                        audio
                    }
                    home "/srv/bob"
                    uid 1001
                    comment "Bob Smith"
                    primary_group "users"
                }
            }
            "#,
        );

        assert_eq!(user.groups, ["wheel", "audio"]);
        assert_eq!(user.home, Home::Path(PathBuf::from("/srv/bob")));
        assert_eq!(user.uid, Some(1001));
        assert_eq!(user.comment.as_deref(), Some("Bob Smith"));
        assert_eq!(user.primary_group.as_deref(), Some("users"));
    }

    #[test]
    fn parses_home_false_and_missing_home() {
        let disabled = parse_user(
            r#"
            users {
                alice {
                    home "false"
                }
            }
            "#,
        );
        assert_eq!(disabled.home, Home::Skip);

        let missing = parse_user(
            r#"
            users {
                alice {
                    shell "/bin/sh"
                }
            }
            "#,
        );
        assert_eq!(missing.home, Home::Skip);
    }

    #[test]
    fn parses_boolean_home_values() {
        let enabled = parse_user(
            r#"
            users {
                alice {
                    home #true
                }
            }
            "#,
        );
        assert_eq!(enabled.home, Home::Ensure);

        let disabled = parse_user(
            r#"
            users {
                alice {
                    home #false
                }
            }
            "#,
        );
        assert_eq!(disabled.home, Home::Skip);
    }

    #[test]
    fn rejects_unsafe_names() {
        let document: KdlDocument = r#"
            users {
                "bad name" {
                    shell "/bin/sh"
                }
            }
        "#
        .parse()
        .unwrap();
        let user = document.nodes().first().unwrap().children().unwrap().nodes()[0].clone();

        assert!(User::parse(&user).is_err());
    }

    #[test]
    fn creates_a_missing_user() {
        let user = parse_user(
            r#"
            users {
                alice {
                    shell "/usr/bin/zsh"
                    groups "wheel" "audio" "video"
                    home "true"
                }
            }
            "#,
        );

        assert_eq!(
            user.plan(None, true).changes,
            [Change::Command {
                program: "useradd".to_owned(),
                args: ["-m", "-s", "/usr/bin/zsh", "-G", "wheel,audio,video", "--", "alice"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            }]
        );
    }

    #[test]
    fn creates_a_user_with_a_custom_home() {
        let user = parse_user(
            r#"
            users {
                bob {
                    home "/srv/bob"
                    uid 1001
                    comment "Bob"
                    primary_group "users"
                }
            }
            "#,
        );

        assert_eq!(
            user.plan(None, true).changes,
            [Change::Command {
                program: "useradd".to_owned(),
                args: [
                    "-m",
                    "-d",
                    "/srv/bob",
                    "-u",
                    "1001",
                    "-c",
                    "Bob",
                    "-g",
                    "users",
                    "--",
                    "bob"
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            }]
        );
    }

    #[test]
    fn updates_a_shell_and_replaces_groups_when_pruning() {
        let user = parse_user(
            r#"
            users {
                alice {
                    shell "/usr/bin/zsh"
                    groups "wheel" "audio"
                    home "false"
                }
            }
            "#,
        );
        let mut current = account("alice");
        current.groups = vec!["wheel".to_owned(), "video".to_owned()];

        assert_eq!(
            user.plan(Some(&current), true).changes,
            [
                usermod("alice", &["-s", "/usr/bin/zsh"]),
                usermod("alice", &["-G", "wheel,audio"]),
            ]
        );
    }

    #[test]
    fn only_adds_groups_without_pruning() {
        let user = parse_user(
            r#"
            users {
                alice {
                    groups "wheel" "audio"
                    home "false"
                }
            }
            "#,
        );
        let mut current = account("alice");
        current.groups = vec!["wheel".to_owned(), "video".to_owned()];

        assert_eq!(
            user.plan(Some(&current), false).changes,
            [usermod("alice", &["-aG", "audio"])]
        );
    }

    #[test]
    fn is_up_to_date_when_everything_matches() {
        let dir = temp_dir("up-to-date");
        let user = parse_user(
            r#"
            users {
                alice {
                    shell "/usr/bin/zsh"
                    groups "wheel" "audio"
                    home "true"
                }
            }
            "#,
        );
        let mut current = account("alice");
        current.shell = "/usr/bin/zsh".to_owned();
        current.groups = vec!["wheel".to_owned(), "audio".to_owned()];
        current.home = dir.clone();

        assert!(user.plan(Some(&current), true).changes.is_empty());
        assert_eq!(user.status(Some(&current)), "up to date");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_a_missing_home_directory() {
        let dir = temp_dir("missing-home");
        let home = dir.join("alice");
        let user = parse_user(
            r#"
            users {
                alice {
                    home "true"
                }
            }
            "#,
        );
        let mut current = account("alice");
        current.home = home.clone();

        assert_eq!(
            user.plan(Some(&current), true).changes,
            [create_home("alice", "alice", &home)]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn moves_a_user_to_a_declared_home() {
        let user = parse_user(
            r#"
            users {
                alice {
                    home "/srv/alice"
                }
            }
            "#,
        );
        let current = account("alice");

        assert_eq!(
            user.plan(Some(&current), true).changes,
            [usermod("alice", &["-d", "/srv/alice", "-m"])]
        );
    }

    #[test]
    fn reads_passwd_and_group_memberships() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
alice:x:1000:1000:Alice:/home/alice:/usr/bin/zsh
";
        let group = "\
root:x:0:
wheel:x:998:alice
users:x:100:alice,bob
alice:x:1000:
";

        let accounts = parse_accounts(passwd, group);

        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].primary_group, "root");
        assert_eq!(accounts[1].primary_group, "alice");
        assert_eq!(accounts[1].comment, "Alice");
        assert_eq!(accounts[1].home, PathBuf::from("/home/alice"));
        assert_eq!(accounts[1].shell, "/usr/bin/zsh");
        assert_eq!(accounts[1].groups, ["wheel", "users"]);
    }

    #[test]
    fn skips_malformed_passwd_and_group_lines() {
        let accounts = parse_accounts("broken\nalice:x:1000:1000::/home/alice:/bin/sh\n", "broken\n");

        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name, "alice");
        assert!(accounts[0].groups.is_empty());
    }
}
