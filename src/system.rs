//! Package and service units.
//!
//! Any node with a `require` block is a unit. Its `list` command reports what is
//! currently present; the difference from `require` is what gets changed.
//! Without a `list` command every requirement is treated as missing.
//!
//! `install` (or `cmd` when there is no `install`) adds missing requirements,
//! and `remove` deletes extras. A unit with `batch "true"` installs all missing
//! names in one invocation and removes all extra names in one invocation;
//! otherwise each name gets its own invocation.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::process::Command;

use kdl::KdlNode;

use crate::change::{Change, Plan};
use crate::kdl_util::first_string_argument;

#[derive(Debug, Default)]
pub struct Unit {
    pub path: String,
    pub requirements: Vec<String>,
    pub commands: BTreeMap<String, String>,
    pub batch: bool,
}

#[cfg(test)]
pub fn collect_units(node: &KdlNode, parent_path: &str, units: &mut Vec<Unit>) {
    let name = node.name().value();
    let path = if parent_path.is_empty() {
        name.to_owned()
    } else {
        format!("{parent_path}/{name}")
    };

    let unit = Unit::parse(node, &path);
    if unit.has_requirements() {
        units.push(unit);
        return;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            collect_units(child, &path, units);
        }
    }
}

impl Unit {
    pub fn parse(node: &KdlNode, path: &str) -> Self {
        let mut unit = Unit {
            path: path.to_owned(),
            ..Self::default()
        };

        let Some(children) = node.children() else {
            return unit;
        };

        for child in children.nodes() {
            match child.name().value() {
                "require" => unit.requirements = parse_requirements(child),
                "batch" => unit.batch = first_string_argument(child) == Some("true"),
                command_name => {
                    if let Some(command) = first_string_argument(child) {
                        unit.commands
                            .insert(command_name.to_owned(), command.to_owned());
                    }
                }
            }
        }

        unit
    }

    pub fn has_requirements(&self) -> bool {
        !self.requirements.is_empty()
    }

    pub fn install_command(&self) -> Option<&str> {
        self.commands
            .get("install")
            .or_else(|| self.commands.get("cmd"))
            .map(String::as_str)
    }

    pub fn remove_command(&self) -> Option<&str> {
        self.commands.get("remove").map(String::as_str)
    }

    pub fn current_items(&self) -> Result<Option<BTreeSet<String>>, Box<dyn Error>> {
        let Some(list_command) = self.commands.get("list") else {
            return Ok(None);
        };

        list_items(list_command).map(Some)
    }

    pub fn plan(&self, remove_extra: bool) -> Result<Plan, Box<dyn Error>> {
        let current = self.current_items()?;
        let missing = self.missing_requirements(current.as_ref());
        let extra = current
            .as_ref()
            .map(|current| self.extra_requirements(current))
            .unwrap_or_default();
        let mut changes = Vec::new();

        if !missing.is_empty() {
            let template = self.install_command().ok_or_else(|| {
                format!("has requirements but no install or cmd command")
            })?;

            for command in expand_template(template, &missing, self.batch) {
                changes.push(Change::Run(command));
            }
        }

        if remove_extra && !extra.is_empty() {
            match self.remove_command() {
                Some(template) => {
                    for command in expand_template(template, &extra, self.batch) {
                        changes.push(Change::Run(command));
                    }
                }
                None => eprintln!(
                    "{}: {} extra item(s), but no remove command",
                    self.path,
                    extra.len()
                ),
            }
        }

        Ok(Plan {
            label: self.path.clone(),
            changes,
        })
    }

    fn missing_requirements(&self, current: Option<&BTreeSet<String>>) -> Vec<String> {
        match current {
            Some(current) => self
                .requirements
                .iter()
                .filter(|name| !current.contains(name.as_str()))
                .cloned()
                .collect(),
            None => self.requirements.clone(),
        }
    }

    fn extra_requirements(&self, current: &BTreeSet<String>) -> Vec<String> {
        current
            .iter()
            .filter(|name| !self.requirements.contains(*name))
            .cloned()
            .collect()
    }
}

fn parse_requirements(node: &KdlNode) -> Vec<String> {
    if let Some(children) = node.children() {
        return children
            .nodes()
            .iter()
            .map(|child| child.name().value().to_owned())
            .collect();
    }

    node.entries()
        .iter()
        .filter_map(|entry| entry.value().as_string())
        .map(str::to_owned)
        .collect()
}

pub fn list_items(list_command: &str) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let output = Command::new("sh").arg("-c").arg(list_command).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "list command failed ({}): {list_command}\n{stderr}",
            output.status
        )
        .into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_list_output(&stdout).into_iter().collect())
}

pub fn parse_list_output(output: &str) -> Vec<String> {
    output.lines().filter_map(parse_list_line).collect()
}

fn parse_list_line(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with("total ") {
        return None;
    }

    let entry = line.split_once(" -> ").map_or(line, |(entry, _)| entry);
    let name = entry.split_whitespace().last()?;

    if name == "." || name == ".." {
        return None;
    }

    Some(name.to_owned())
}

fn expand_template(template: &str, names: &[String], batch: bool) -> Vec<String> {
    if batch {
        vec![fill_name_placeholder(template, &names.join(" "))]
    } else {
        names
            .iter()
            .map(|name| fill_name_placeholder(template, name))
            .collect()
    }
}

fn fill_name_placeholder(template: &str, names: &str) -> String {
    template.replace("${name}", names).replace("$name", names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kdl::KdlDocument;

    fn parse_units(text: &str) -> Vec<Unit> {
        let document: KdlDocument = text.parse().unwrap();
        let mut units = Vec::new();
        for node in document.nodes() {
            collect_units(node, "", &mut units);
        }
        units
    }

    fn parse_one_unit(text: &str) -> Unit {
        parse_units(text).into_iter().next().unwrap()
    }

    #[test]
    fn expands_each_requirement_when_batch_is_off() {
        let unit = parse_one_unit(
            r#"
            packages {
                pacman {
                    require {
                        vim
                        git
                    }
                    install "pacman -S $name"
                }
            }
            "#,
        );

        assert_eq!(
            expand_template("pacman -S $name", &unit.requirements, false),
            ["pacman -S vim", "pacman -S git"]
        );
    }

    #[test]
    fn expands_one_command_for_all_requirements_when_batch_is_on() {
        let unit = parse_one_unit(
            r#"
            packages {
                pacman {
                    require {
                        vim
                        git
                    }
                    install "pacman -S $name"
                    batch "true"
                }
            }
            "#,
        );

        assert_eq!(
            expand_template("pacman -S $name", &unit.requirements, true),
            ["pacman -S vim git"]
        );
    }

    #[test]
    fn batches_remove_commands_when_batch_is_on() {
        let unit = parse_one_unit(
            r#"
            packages {
                pacman {
                    require { vim }
                    remove "pacman -R $name"
                    list "printf 'vim\\ngit\\nneovim\\n'"
                    batch "true"
                }
            }
            "#,
        );

        let plan = unit.plan(true).unwrap();

        assert_eq!(
            plan.changes,
            [Change::Run("pacman -R git neovim".to_owned())]
        );
    }

    #[test]
    fn falls_back_to_cmd_for_a_section_that_holds_requirements_directly() {
        let unit = parse_one_unit(
            r#"
            services {
                require { NetworkManager }
                cmd "rc-update $name add default"
            }
            "#,
        );

        assert_eq!(unit.path, "services");
        assert_eq!(unit.install_command(), Some("rc-update $name add default"));
    }

    #[test]
    fn finds_units_nested_inside_sections() {
        let unit = parse_one_unit(
            r#"
            services {
                enable {
                    require { NetworkManager }
                    cmd "rc-update $name add default"
                }
            }
            "#,
        );

        assert_eq!(unit.path, "services/enable");
    }

    #[test]
    fn reads_plain_and_ls_style_list_output() {
        let output = "\
total 0
drwxr-xr-x 2 root root 4096 Nov 24 17:00 .
drwxr-xr-x 2 root root 4096 Nov 24 17:00 ..
lrwxrwxrwx 1 root root   13 Nov 24 17:00 NetworkManager -> /etc/dinit.d/NetworkManager
vim
git
";

        assert_eq!(parse_list_output(output), ["NetworkManager", "vim", "git"]);
    }

    #[test]
    fn calculates_missing_and_extra_requirements() {
        let unit = parse_one_unit(
            r#"
            packages {
                pacman {
                    require {
                        vim
                        git
                    }
                    install "pacman -S $name"
                }
            }
            "#,
        );
        let current: BTreeSet<String> = ["git", "neovim"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        assert_eq!(unit.missing_requirements(Some(&current)), ["vim"]);
        assert_eq!(unit.extra_requirements(&current), ["neovim"]);
    }

    #[test]
    fn treats_every_requirement_as_missing_without_a_list_command() {
        let unit = parse_one_unit(
            r#"
            packages {
                pacman {
                    require {
                        vim
                        git
                    }
                    install "pacman -S $name"
                }
            }
            "#,
        );

        assert_eq!(unit.missing_requirements(None), ["vim", "git"]);
    }

    #[test]
    fn parses_the_shipped_system_kdl() {
        let units = parse_units(include_str!("../system.kdl"));

        assert_eq!(units.len(), 3);
        assert_eq!(units[0].path, "packages/pacman");
        assert_eq!(units[0].requirements, ["vim", "git", "linux-zen"]);
        assert!(units[0].batch);
        assert_eq!(units[0].commands["list"], "pacman -Qqe");

        assert_eq!(units[1].path, "packages/yay");
        assert!(!units[1].batch);
        assert_eq!(units[1].commands["list"], "yay -Qqe");

        assert_eq!(units[2].path, "services");
        assert_eq!(units[2].requirements, ["NetworkManager"]);
        assert_eq!(
            units[2].commands["remove"],
            "sudo dinitctl disable $name"
        );
        assert_eq!(units[2].commands["list"], "ls -la /etc/dinit.d/boot.d");
    }
}
