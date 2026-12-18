//! Interactive config generation.
//!
//! `--gen-config` asks how packages and services are listed, installed or
//! enabled, and removed or disabled. It then runs each list command once and
//! writes the current items into the `require` block, so applying the new
//! config starts from what the machine already has.
//!
//! User accounts are not asked about. Every local account with a regular UID is
//! written to a `users` block.

use std::error::Error;
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;

use crate::system;
use crate::users::{self, Account};

#[derive(Debug)]
pub struct PackageManager {
    pub name: String,
    pub list: String,
    pub install: String,
    pub remove: Option<String>,
    pub batch: bool,
    pub items: Vec<String>,
}

#[derive(Debug)]
pub struct ServiceGroup {
    pub list: String,
    pub enable: String,
    pub disable: Option<String>,
    pub batch: bool,
    pub items: Vec<String>,
}

pub fn run(path: &Path) -> Result<(), Box<dyn Error>> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();

    let config = generate(&mut input, &mut output)?;

    if path == Path::new("-") {
        output.write_all(config.as_bytes())?;
        output.flush()?;
        return Ok(());
    }

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, config)?;
    writeln!(output, "\nwrote {}", path.display())?;

    Ok(())
}

pub fn generate<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
) -> Result<String, Box<dyn Error>> {
    writeln!(
        output,
        "Answer a few questions and replkit will write a config."
    )?;
    writeln!(output)?;

    let packages = ask_packages(input, output)?;
    let services = ask_services(input, output)?;
    let accounts = managed_accounts()?;

    Ok(render(&accounts, &packages, services.as_ref()))
}

fn managed_accounts() -> Result<Vec<Account>, Box<dyn Error>> {
    let mut accounts: Vec<Account> = users::read_accounts()?
        .into_iter()
        .filter(|account| account.uid >= 1000 && account.uid != 65534)
        .collect();
    accounts.sort_by_key(|account| account.uid);
    Ok(accounts)
}

fn ask_packages<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
) -> Result<Vec<PackageManager>, Box<dyn Error>> {
    writeln!(output, "Packages")?;

    if !ask_bool(input, output, "  manage packages? [Y/n]: ", true)? {
        return Ok(Vec::new());
    }

    let mut packages = Vec::new();

    loop {
        let name = ask_required(
            input,
            output,
            "  package manager name (for example pacman): ",
        )?;
        let list = ask_required(input, output, "  list command (for example pacman -Qqe): ")?;
        let install = ask_required(
            input,
            output,
            "  install command, using $name for the package: ",
        )?;
        let remove = ask_optional(
            input,
            output,
            "  remove command, using $name (blank for none): ",
        )?;
        let batch = ask_bool(
            input,
            output,
            "  install and remove in one command at a time? [y/N]: ",
            false,
        )?;

        writeln!(output, "  reading current packages with `{list}`...")?;
        let items = system::list_items(&list)
            .map_err(|error| format!("{name}: {error}"))?
            .into_iter()
            .collect();

        packages.push(PackageManager {
            name,
            list,
            install,
            remove,
            batch,
            items,
        });

        if !ask_bool(
            input,
            output,
            "  add another package manager? [y/N]: ",
            false,
        )? {
            break;
        }
    }

    Ok(packages)
}

fn ask_services<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
) -> Result<Option<ServiceGroup>, Box<dyn Error>> {
    writeln!(output)?;
    writeln!(output, "Services")?;

    if !ask_bool(input, output, "  manage services? [Y/n]: ", true)? {
        return Ok(None);
    }

    let list = ask_required(
        input,
        output,
        "  list command (for example ls /etc/dinit.d/boot.d): ",
    )?;
    let enable = ask_required(
        input,
        output,
        "  enable command, using $name for the service: ",
    )?;
    let disable = ask_optional(
        input,
        output,
        "  disable command, using $name (blank for none): ",
    )?;
    let batch = ask_bool(
        input,
        output,
        "  enable and disable in one command at a time? [y/N]: ",
        false,
    )?;

    writeln!(output, "  reading current services with `{list}`...")?;
    let items = system::list_items(&list)
        .map_err(|error| format!("services: {error}"))?
        .into_iter()
        .collect();

    Ok(Some(ServiceGroup {
        list,
        enable,
        disable,
        batch,
        items,
    }))
}

fn ask<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    question: &str,
) -> Result<String, Box<dyn Error>> {
    write!(output, "{question}")?;
    output.flush()?;

    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err("input closed before the config was complete".into());
    }

    Ok(line.trim().to_owned())
}

fn ask_required<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    question: &str,
) -> Result<String, Box<dyn Error>> {
    loop {
        let answer = ask(input, output, question)?;
        if !answer.is_empty() {
            return Ok(answer);
        }
        writeln!(output, "  a value is required")?;
    }
}

fn ask_optional<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    question: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let answer = ask(input, output, question)?;
    Ok((!answer.is_empty()).then_some(answer))
}

fn ask_bool<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    question: &str,
    default: bool,
) -> Result<bool, Box<dyn Error>> {
    loop {
        let answer = ask(input, output, question)?;
        if answer.is_empty() {
            return Ok(default);
        }

        match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => writeln!(output, "  please answer y or n")?,
        }
    }
}

pub fn render(
    accounts: &[Account],
    packages: &[PackageManager],
    services: Option<&ServiceGroup>,
) -> String {
    let mut output = String::new();
    output.push_str("// Generated by `replkit --gen-config`.\n");

    render_users(&mut output, accounts);
    render_packages(&mut output, packages);

    if let Some(services) = services {
        render_services(&mut output, services);
    }

    output
}

fn render_users(output: &mut String, accounts: &[Account]) {
    if accounts.is_empty() {
        return;
    }

    output.push_str("\nusers {\n");
    for account in accounts {
        output.push_str(&format!("    {} {{\n", identifier(&account.name)));

        if !account.shell.is_empty() {
            output.push_str(&format!("        shell {}\n", string(&account.shell)));
        }
        if !account.groups.is_empty() {
            output.push_str("        groups");
            for group in &account.groups {
                output.push(' ');
                output.push_str(&string(group));
            }
            output.push('\n');
        }

        output.push_str(&format!(
            "        home {}\n",
            string(&account.home.display().to_string())
        ));
        output.push_str(&format!("        uid {}\n", account.uid));

        if !account.comment.is_empty() {
            output.push_str(&format!("        comment {}\n", string(&account.comment)));
        }
        if !account.primary_group.is_empty() {
            output.push_str(&format!(
                "        primary_group {}\n",
                string(&account.primary_group)
            ));
        }

        output.push_str("    }\n");
    }
    output.push_str("}\n");
}

fn render_packages(output: &mut String, packages: &[PackageManager]) {
    if packages.is_empty() {
        return;
    }

    output.push_str("\npackages {\n");
    for package in packages {
        output.push_str(&format!("    {} {{\n", identifier(&package.name)));
        render_require(output, &package.items, "        ");
        output.push_str(&format!("        install {}\n", string(&package.install)));
        if let Some(remove) = &package.remove {
            output.push_str(&format!("        remove {}\n", string(remove)));
        }
        output.push_str(&format!("        list {}\n", string(&package.list)));
        if package.batch {
            output.push_str("        batch \"true\"\n");
        }
        output.push_str("    }\n");
    }
    output.push_str("}\n");
}

fn render_services(output: &mut String, services: &ServiceGroup) {
    output.push_str("\nservices {\n");
    render_require(output, &services.items, "    ");
    output.push_str(&format!("    cmd {}\n", string(&services.enable)));
    if let Some(disable) = &services.disable {
        output.push_str(&format!("    remove {}\n", string(disable)));
    }
    output.push_str(&format!("    list {}\n", string(&services.list)));
    if services.batch {
        output.push_str("    batch \"true\"\n");
    }
    output.push_str("}\n");
}

fn render_require(output: &mut String, items: &[String], indent: &str) {
    let mut items = items.to_vec();
    items.sort();

    output.push_str(indent);
    output.push_str("require {\n");
    for item in &items {
        output.push_str(indent);
        output.push_str("    ");
        output.push_str(&identifier(item));
        output.push('\n');
    }
    output.push_str(indent);
    output.push_str("}\n");
}

fn identifier(value: &str) -> String {
    let mut characters = value.chars();
    let valid = match characters.next() {
        Some(first) => {
            (first.is_ascii_alphabetic() || first == '_')
                && characters.all(|character| {
                    character.is_ascii_alphanumeric() || "_-+@.".contains(character)
                })
        }
        None => false,
    };

    if valid {
        value.to_owned()
    } else {
        string(value)
    }
}

fn string(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');

    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                output.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character => output.push(character),
        }
    }

    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;

    fn account(name: &str) -> Account {
        Account {
            name: name.to_owned(),
            uid: 1000,
            gid: 1000,
            primary_group: name.to_owned(),
            comment: String::new(),
            home: PathBuf::from(format!("/home/{name}")),
            shell: "/usr/bin/zsh".to_owned(),
            groups: vec!["wheel".to_owned(), "audio".to_owned()],
        }
    }

    #[test]
    fn asks_for_commands_and_saves_current_items() {
        let answers = "\
y
pacman
printf 'vim\\ngit\\n'
sudo pacman -S $name
sudo pacman -R $name
y
n
y
printf 'NetworkManager\\n'
sudo dinitctl enable $name
sudo dinitctl disable $name
n
";
        let mut input = Cursor::new(answers);
        let mut output = Vec::new();

        let config = generate(&mut input, &mut output).unwrap();

        assert!(
            config.contains("        require {\n            git\n            vim\n        }\n")
        );
        assert!(config.contains("        install \"sudo pacman -S $name\"\n"));
        assert!(config.contains("        remove \"sudo pacman -R $name\"\n"));
        assert!(config.contains("        list \"printf 'vim\\\\ngit\\\\n'\"\n"));
        assert!(config.contains("        batch \"true\"\n"));
        assert!(config.contains("    require {\n        NetworkManager\n    }\n"));
        assert!(config.contains("    cmd \"sudo dinitctl enable $name\"\n"));
        assert!(config.contains("    remove \"sudo dinitctl disable $name\"\n"));
    }

    #[test]
    fn renders_users_packages_and_services() {
        let packages = [PackageManager {
            name: "pacman".to_owned(),
            list: "pacman -Qqe".to_owned(),
            install: "sudo pacman -S $name".to_owned(),
            remove: Some("sudo pacman -R $name".to_owned()),
            batch: true,
            items: vec!["vim".to_owned(), "git".to_owned()],
        }];
        let services = ServiceGroup {
            list: "ls /etc/dinit.d/boot.d".to_owned(),
            enable: "sudo dinitctl enable $name".to_owned(),
            disable: Some("sudo dinitctl disable $name".to_owned()),
            batch: false,
            items: vec!["NetworkManager".to_owned()],
        };

        let config = render(&[account("alice")], &packages, Some(&services));

        assert_eq!(
            config,
            "\
// Generated by `replkit --gen-config`.

users {
    alice {
        shell \"/usr/bin/zsh\"
        groups \"wheel\" \"audio\"
        home \"/home/alice\"
        uid 1000
        primary_group \"alice\"
    }
}

packages {
    pacman {
        require {
            git
            vim
        }
        install \"sudo pacman -S $name\"
        remove \"sudo pacman -R $name\"
        list \"pacman -Qqe\"
        batch \"true\"
    }
}

services {
    require {
        NetworkManager
    }
    cmd \"sudo dinitctl enable $name\"
    remove \"sudo dinitctl disable $name\"
    list \"ls /etc/dinit.d/boot.d\"
}
"
        );
    }

    #[test]
    fn generated_config_is_valid_kdl() {
        let packages = [PackageManager {
            name: "pacman".to_owned(),
            list: "pacman -Qqe".to_owned(),
            install: "sudo pacman -S $name".to_owned(),
            remove: None,
            batch: false,
            items: vec!["vim".to_owned(), "gcc-libs".to_owned()],
        }];
        let config = render(&[account("alice")], &packages, None);

        let document: kdl::KdlDocument = config.parse().unwrap();
        assert_eq!(document.nodes().len(), 2);
    }

    #[test]
    fn quotes_values_that_are_not_bare_identifiers() {
        assert_eq!(identifier("vim"), "vim");
        assert_eq!(identifier("gcc-libs"), "gcc-libs");
        assert_eq!(identifier("python@3.12"), "python@3.12");
        assert_eq!(identifier("9front"), "\"9front\"");
        assert_eq!(identifier("bad name"), "\"bad name\"");
        assert_eq!(string("a \"quote\"\n"), "\"a \\\"quote\\\"\\n\"");
    }
}
