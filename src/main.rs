mod change;
mod gen_config;
mod hash;
mod house;
mod ids;
mod kdl_util;
mod path;
mod system;
mod users;

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kdl::{KdlDocument, KdlNode};

use change::Plan;

#[derive(Debug, Default)]
struct Declaration {
    units: Vec<system::Unit>,
    house: Vec<house::Entry>,
    users: Vec<users::User>,
}

impl Declaration {
    fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let mut declaration = Self::default();
        let mut seen = HashSet::new();
        load_file(path, &mut seen, &mut declaration)?;
        Ok(declaration)
    }

    fn apply(&self, dry_run: bool, remove_extra: bool) -> Result<(), Box<dyn Error>> {
        let plans = self.plans(remove_extra)?;
        print_plans(&plans, !dry_run)
    }

    fn diff(&self, remove_extra: bool) -> Result<(), Box<dyn Error>> {
        let plans = self.plans(remove_extra)?;
        print_plans(&plans, false)
    }

    fn list(&self) -> Result<(), Box<dyn Error>> {
        if !self.users.is_empty() {
            let accounts = users::read_accounts()?;
            for user in &self.users {
                let current = accounts.iter().find(|account| account.name == user.name);
                println!("{}:", user.label());
                println!("  {}", user.status(current));
            }
        }

        for unit in &self.units {
            match unit.current_items()? {
                Some(items) => {
                    println!("{}:", unit.path);
                    for item in items {
                        println!("  {item}");
                    }
                }
                None => println!("{}: no list command", unit.path),
            }
        }

        for entry in &self.house {
            println!("{}:", entry.label());
            println!("  {}", entry.status()?);
        }

        Ok(())
    }

    fn plans(&self, remove_extra: bool) -> Result<Vec<Plan>, Box<dyn Error>> {
        let mut plans = Vec::new();

        if !self.users.is_empty() {
            let accounts = users::read_accounts()?;
            for user in &self.users {
                let current = accounts.iter().find(|account| account.name == user.name);
                plans.push(user.plan(current, remove_extra));
            }
        }

        for unit in &self.units {
            plans.push(
                unit.plan(remove_extra)
                    .map_err(|error| format!("{}: {error}", unit.path))?,
            );
        }

        for entry in &self.house {
            plans.push(
                entry
                    .plan()
                    .map_err(|error| format!("{}: {error}", entry.label()))?,
            );
        }

        Ok(plans)
    }
}

fn load_file(
    path: &Path,
    seen: &mut HashSet<PathBuf>,
    declaration: &mut Declaration,
) -> Result<(), Box<dyn Error>> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(canonical) {
        return Ok(());
    }

    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    parse_document(&text, base, path, seen, declaration)
}

fn parse_document(
    text: &str,
    base: &Path,
    source: &Path,
    seen: &mut HashSet<PathBuf>,
    declaration: &mut Declaration,
) -> Result<(), Box<dyn Error>> {
    let document: KdlDocument = text
        .parse()
        .map_err(|error| format!("{}: failed to parse KDL: {error}", source.display()))?;

    for node in document.nodes() {
        visit(node, "", base, seen, declaration)?;
    }

    Ok(())
}

fn visit(
    node: &KdlNode,
    parent_path: &str,
    base: &Path,
    seen: &mut HashSet<PathBuf>,
    declaration: &mut Declaration,
) -> Result<(), Box<dyn Error>> {
    let name = node.name().value();
    let path = if parent_path.is_empty() {
        name.to_owned()
    } else {
        format!("{parent_path}/{name}")
    };

    if name == "import" {
        for imported in import_paths(node, base) {
            load_file(&imported, seen, declaration)?;
        }
        return Ok(());
    }

    if users::is_section(node) {
        declaration.users.extend(users::parse_section(node)?);
        return Ok(());
    }

    if house::is_entry(node) {
        declaration.house.push(house::Entry::parse(node, base)?);
        return Ok(());
    }

    let unit = system::Unit::parse(node, &path);
    if unit.has_requirements() {
        declaration.units.push(unit);
        return Ok(());
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            visit(child, &path, base, seen, declaration)?;
        }
    }

    Ok(())
}

fn import_paths(node: &KdlNode, base: &Path) -> Vec<PathBuf> {
    node.entries()
        .iter()
        .filter_map(|entry| entry.value().as_string())
        .map(path::expand)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        })
        .collect()
}

fn print_plans(plans: &[Plan], execute: bool) -> Result<(), Box<dyn Error>> {
    for plan in plans {
        if plan.changes.is_empty() {
            println!("{}: up to date", plan.label);
            continue;
        }

        println!("{}:", plan.label);
        for change in &plan.changes {
            println!("  + {}", change.description());
            if execute {
                change
                    .execute()
                    .map_err(|error| format!("{}: {error}", plan.label))?;
            }
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum Action {
    Apply,
    List,
    Diff,
    GenerateConfig,
}

struct Options {
    path: PathBuf,
    action: Action,
    dry_run: bool,
    remove_extra: bool,
}

impl Options {
    fn from_arguments() -> Self {
        let mut path = None;
        let mut action = Action::Apply;
        let mut dry_run = false;
        let mut remove_extra = true;

        for argument in env::args_os().skip(1) {
            match argument.to_str() {
                Some("apply") => action = Action::Apply,
                Some("list") => action = Action::List,
                Some("diff" | "plan") => action = Action::Diff,
                Some("--gen-config") => action = Action::GenerateConfig,
                Some("--dry-run" | "-n") => dry_run = true,
                Some("--prune") => remove_extra = true,
                Some("--no-prune") => remove_extra = false,
                Some("--help" | "-h") => {
                    print_help();
                    std::process::exit(0);
                }
                _ => path = Some(PathBuf::from(argument)),
            }
        }

        Self {
            path: path.unwrap_or_else(|| PathBuf::from("/etc/replkit/system.kdl")),
            action,
            dry_run,
            remove_extra,
        }
    }
}

fn print_help() {
    println!("usage: replkit [apply|list|diff] [--dry-run] [--no-prune] [config.kdl]");
    println!("       replkit --gen-config [config.kdl]");
    println!();
    println!("  apply  make the system match the declaration (default)");
    println!("  list   print what each unit or entry currently has");
    println!("  diff   print the changes apply would make");
    println!();
    println!("  --dry-run, -n  print changes without applying them");
    println!("  --no-prune     keep extra package or service requirements");
    println!();
    println!("  --gen-config   ask how packages and services are managed, then");
    println!("                 write a config with the current items listed.");
    println!("                 Use - as the path to print the config instead.");
    println!();
    println!("  config.kdl defaults to /etc/replkit/system.kdl.");
    println!("  import \"house.kdl\" in a config file to load another declaration.");
    println!("  house entries manage links, copies, files, directories, and removals.");
    println!("  users are created and updated, but never deleted.");
}

fn main() -> ExitCode {
    let options = Options::from_arguments();

    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("replkit: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: &Options) -> Result<(), Box<dyn Error>> {
    if let Action::GenerateConfig = options.action {
        return gen_config::run(&options.path);
    }

    let declaration = Declaration::load(&options.path)?;

    match options.action {
        Action::Apply => declaration.apply(options.dry_run, options.remove_extra),
        Action::List => declaration.list(),
        Action::Diff => declaration.diff(options.remove_extra),
        Action::GenerateConfig => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use change::Change;

    fn shipped_config() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("system.kdl")
    }

    #[test]
    fn loads_imported_house_entries() {
        let declaration = Declaration::load(&shipped_config()).unwrap();

        assert_eq!(declaration.units.len(), 3);
        assert_eq!(declaration.house.len(), 2);
    }

    #[test]
    fn ignores_repeated_imports() {
        let directory = env::temp_dir().join(format!("replkit-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        let imported = directory.join("house.kdl");
        fs::write(
            &imported,
            r#"
            "/tmp/a" {
                operation "symlink"
                fetch "local"
                source "/tmp/a-source"
            }
            "#,
        )
        .unwrap();

        let root = directory.join("system.kdl");
        fs::write(
            &root,
            r#"
            import "house.kdl"
            import "house.kdl"
            "#,
        )
        .unwrap();

        let declaration = Declaration::load(&root).unwrap();
        assert_eq!(declaration.house.len(), 1);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn keeps_import_cycles_from_looping() {
        let directory = env::temp_dir().join(format!("replkit-cycle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        fs::write(directory.join("a.kdl"), "import \"b.kdl\"\n").unwrap();
        fs::write(directory.join("b.kdl"), "import \"a.kdl\"\n").unwrap();

        let declaration = Declaration::load(&directory.join("a.kdl")).unwrap();
        assert!(declaration.units.is_empty());
        assert!(declaration.house.is_empty());

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loads_users_section() {
        let directory = env::temp_dir().join(format!("replkit-users-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        let root = directory.join("system.kdl");
        fs::write(
            &root,
            r#"
            users {
                alice {
                    shell "/usr/bin/zsh"
                    groups "wheel" "audio" "video"
                    home "true"
                }
            }
            "#,
        )
        .unwrap();

        let declaration = Declaration::load(&root).unwrap();
        assert_eq!(declaration.users.len(), 1);
        assert_eq!(declaration.users[0].name, "alice");
        assert!(declaration.units.is_empty());

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn describes_each_kind_of_change() {
        let symlink = Change::Symlink {
            source: PathBuf::from("/from"),
            target: PathBuf::from("/to"),
        };
        assert_eq!(symlink.description(), "symlink /to -> /from");

        let copy = Change::Copy {
            source: PathBuf::from("/from"),
            target: PathBuf::from("/to"),
        };
        assert_eq!(copy.description(), "copy /from -> /to");

        assert_eq!(
            Change::Run("echo hi".to_owned()).description(),
            "echo hi"
        );

        let command = Change::Command {
            program: "usermod".to_owned(),
            args: vec![
                "-c".to_owned(),
                "Alice Smith".to_owned(),
                "alice".to_owned(),
            ],
        };
        assert_eq!(command.description(), "usermod -c 'Alice Smith' alice");
    }
}
