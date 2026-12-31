//! The programs of this machine that a job may ask for by version.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const BLENDER: &str = "blender";
/// This same program, which does the pieces of a kernel. All have to agree on how.
pub const SOBRAS: &str = "sobras";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Every version of Blender here, with where it is: those it is told about,
/// the one in PATH and, on Windows, those that its installer left.
pub fn blenders(told: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    let installed = installed(std::env::var_os("ProgramFiles").as_deref().map(Path::new));
    for path in told.iter().cloned().chain([PathBuf::from(BLENDER)]).chain(installed) {
        match version(&path) {
            Some(version) => {
                found.entry(version).or_insert(path);
            }
            None if told.contains(&path) => {
                eprintln!("{} does not answer as Blender does", path.display());
            }
            None => {}
        }
    }
    found
}

fn installed(programs: Option<&Path>) -> Vec<PathBuf> {
    let folder = programs.map(|programs| programs.join("Blender Foundation"));
    let entries = folder.and_then(|folder| std::fs::read_dir(folder).ok());
    let versions = entries.into_iter().flatten().flatten();
    versions.map(|entry| entry.path().join("blender.exe")).filter(|path| path.exists()).collect()
}

fn version(program: &Path) -> Option<String> {
    let answer = Command::new(program).arg("--version").stdin(Stdio::null()).output().ok()?;
    read_version(&String::from_utf8_lossy(&answer.stdout))
}

/// `Blender 5.2.1 LTS`, maybe after some warnings.
fn read_version(text: &str) -> Option<String> {
    let version = text.lines().find_map(|line| line.strip_prefix("Blender "))?;
    let version = version.split_whitespace().next()?;
    version.starts_with(|first: char| first.is_ascii_digit()).then(|| version.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::tests::Folder;

    #[test]
    fn reads_what_blender_says_of_itself() {
        let text = "WARNING: no display\nBlender 5.2.1 LTS\n\tbuild date: 2026-08-18\n";
        assert_eq!(read_version(text).as_deref(), Some("5.2.1"));
        assert_eq!(read_version("Blender quit\n"), None);
        assert_eq!(read_version(""), None);
    }

    #[test]
    fn finds_every_version_that_was_installed() {
        let folder = Folder::new();
        assert!(installed(Some(&folder.0)).is_empty());
        for name in ["Blender 5.2", "Blender 5.3", "Launcher"] {
            std::fs::create_dir_all(folder.0.join("Blender Foundation").join(name)).unwrap();
        }
        for name in ["Blender 5.2", "Blender 5.3"] {
            let path = folder.0.join("Blender Foundation").join(name).join("blender.exe");
            std::fs::write(path, "").unwrap();
        }
        assert_eq!(installed(Some(&folder.0)).len(), 2);
    }
}
