//! `ondisk -- <lister>`: run the lister and read its output.

use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// fd's own exec flags would run commands before ondisk filters, so they are refused.
/// Returns the offending argument.
pub fn refused_flag(lister: &[String]) -> Option<String> {
    let program = lister.first()?;
    let stem = Path::new(program)
        .file_stem()?
        .to_string_lossy()
        .to_lowercase();
    if stem != "fd" && stem != "fdfind" {
        return None;
    }
    lister[1..]
        .iter()
        .find(|arg| {
            let arg = arg.as_str();
            let long = matches!(arg, "--exec" | "--exec-batch")
                || arg.starts_with("--exec=")
                || arg.starts_with("--exec-batch=");
            let short = arg.len() > 1
                && arg.starts_with('-')
                && !arg.starts_with("--")
                && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
                && arg.contains(['x', 'X']);
            long || short
        })
        .cloned()
}

/// Starts the lister with its output piped to ondisk; stdin and stderr are shared.
pub fn spawn(lister: &[String]) -> io::Result<Child> {
    Command::new(&lister[0])
        .args(&lister[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn refuses_fd_exec_flags() {
        assert_eq!(
            refused_flag(&words(&["fd", "-x", "echo"])),
            Some("-x".into())
        );
        assert_eq!(
            refused_flag(&words(&["fd.exe", "-HIX", "rm"])),
            Some("-HIX".into())
        );
        assert_eq!(
            refused_flag(&words(&[r"C:\bin\fd.exe", "--exec-batch", "rm"])),
            Some("--exec-batch".into())
        );
        assert_eq!(
            refused_flag(&words(&["fdfind", "--exec=echo"])),
            Some("--exec=echo".into())
        );
    }

    #[test]
    fn allows_other_flags_and_listers() {
        assert_eq!(
            refused_flag(&words(&["fd", "-e", "x", "--exclude", "y", "-H"])),
            None
        );
        assert_eq!(refused_flag(&words(&["rg", "--files", "-x"])), None);
        assert_eq!(refused_flag(&[]), None);
    }
}
