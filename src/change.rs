use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::hash::sha256_file;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Run(String),
    Command { program: String, args: Vec<String> },
    Remove(PathBuf),
    Symlink { source: PathBuf, target: PathBuf },
    Copy { source: PathBuf, target: PathBuf },
    Fetch { url: String, to: PathBuf, sha256: String },
    Write {
        path: PathBuf,
        content: String,
        mode: u32,
        owner: Option<String>,
        group: Option<String>,
    },
}

#[derive(Debug)]
pub struct Plan {
    pub label: String,
    pub changes: Vec<Change>,
}

impl Change {
    pub fn description(&self) -> String {
        match self {
            Change::Run(command) => command.clone(),
            Change::Command { program, args } => render_command(program, args),
            Change::Remove(path) => format!("remove {}", path.display()),
            Change::Symlink { source, target } => {
                format!("symlink {} -> {}", target.display(), source.display())
            }
            Change::Copy { source, target } => {
                format!("copy {} -> {}", source.display(), target.display())
            }
            Change::Fetch { url, to, .. } => format!("fetch {url} -> {}", to.display()),
            Change::Write { path, .. } => format!("write {}", path.display()),
        }
    }

    pub fn execute(&self) -> Result<(), Box<dyn Error>> {
        match self {
            Change::Run(command) => run(command),
            Change::Command { program, args } => run_program(program, args),
            Change::Remove(path) => remove(path),
            Change::Symlink { source, target } => replace_with_symlink(source, target),
            Change::Copy { source, target } => copy_tree(source, target),
            Change::Fetch { url, to, sha256 } => fetch(url, to, sha256),
            Change::Write {
                path,
                content,
                mode,
                owner,
                group,
            } => write_file(
                path,
                content,
                *mode,
                owner.as_deref(),
                group.as_deref(),
            ),
        }
    }
}

pub fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn run(command: &str) -> Result<(), Box<dyn Error>> {
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .status()?;

    if !status.success() {
        return Err(format!("command failed ({status}): {command}").into());
    }

    Ok(())
}

fn run_program(program: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let status = std::process::Command::new(program).args(args).status()?;

    if !status.success() {
        return Err(format!(
            "command failed ({status}): {}",
            render_command(program, args)
        )
        .into());
    }

    Ok(())
}

fn render_command(program: &str, args: &[String]) -> String {
    let mut parts = vec![program.to_owned()];
    parts.extend(args.iter().map(|arg| quote_argument(arg)));
    parts.join(" ")
}

fn quote_argument(argument: &str) -> String {
    let safe = !argument.is_empty()
        && argument.chars().all(|character| {
            character.is_ascii_alphanumeric() || "-_./=,:@+".contains(character)
        });

    if safe {
        argument.to_owned()
    } else {
        format!("'{}'", argument.replace('\'', "'\\''"))
    }
}

fn remove(path: &Path) -> Result<(), Box<dyn Error>> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };

    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }

    Ok(())
}

fn replace_with_symlink(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    remove(target)?;
    symlink(source, target)?;
    Ok(())
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    let metadata = fs::symlink_metadata(source)?;

    if metadata.is_symlink() {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        remove(target)?;
        symlink(fs::read_link(source)?, target)?;
        return Ok(());
    }

    if metadata.is_dir() {
        fs::create_dir_all(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()))?;
        }
        return Ok(());
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, target)?;
    Ok(())
}

fn write_file(
    path: &Path,
    content: &str,
    mode: u32,
    owner: Option<&str>,
    group: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let temp = temp_path(path);
    let result = (|| {
        let mut file = create_temp(&temp)?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        drop(file);

        if owner.is_some() || group.is_some() {
            let spec = match (owner, group) {
                (Some(owner), Some(group)) => format!("{owner}:{group}"),
                (Some(owner), None) => owner.to_owned(),
                (None, Some(group)) => format!(":{group}"),
                (None, None) => unreachable!("owner or group is set"),
            };
            let status = std::process::Command::new("chown")
                .arg(&spec)
                .arg(&temp)
                .status()?;
            if !status.success() {
                return Err(format!("chown failed ({status}): {spec}").into());
            }
        }

        fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
        fs::rename(&temp, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }

    result
}

fn create_temp(path: &Path) -> Result<File, Box<dyn Error>> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };

    match open() {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::remove_file(path)?;
            Ok(open()?)
        }
        Err(error) => Err(error.into()),
    }
}

fn temp_path(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".{name}.replkit-{}-{id}.tmp",
        std::process::id()
    ))
}

fn fetch(url: &str, to: &Path, expected: &str) -> Result<(), Box<dyn Error>> {
    install_crypto_provider();
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }

    let partial = partial_path(to);
    let result = download_and_verify(url, &partial, expected);
    if result.is_err() {
        let _ = fs::remove_file(&partial);
        return result;
    }

    fs::rename(&partial, to)?;
    Ok(())
}

fn download_and_verify(url: &str, partial: &Path, expected: &str) -> Result<(), Box<dyn Error>> {
    let mut file = File::create(partial)?;
    let mut response = ureq::get(url).call()?;
    let mut reader = response.body_mut().as_reader();
    let mut buffer = [0u8; 64 * 1024];

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])?;
    }

    file.flush()?;
    drop(file);

    let actual = sha256_file(partial)?;
    if actual != expected {
        return Err(format!("{url}: sha256 mismatch: expected {expected}, got {actual}").into());
    }

    Ok(())
}

fn partial_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    path.with_file_name(format!(".{name}.part"))
}

fn install_crypto_provider() {
    use std::sync::Once;

    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
}
