//! Encode argv for the native MXC backend and resolve Windows programs.
use std::path::{Path, PathBuf};

// MXC's POSIX backends use sh -c. Quote even simple arguments so the first
// argument cannot be interpreted as a shell keyword or assignment.
#[cfg(any(not(windows), test))]
fn posix_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

// ProcessContainer starts a Windows command line directly. Escape according
// to the CRT argv convention, including backslashes before the closing quote.
#[cfg(any(windows, test))]
fn windows_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        let count = if ch == '"' { slashes * 2 + 1 } else { slashes };
        out.extend(std::iter::repeat_n('\\', count));
        out.push(ch);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

// CreateProcessW searches the parent's current directory and PATH before the
// child environment becomes active. Resolve program names against the same
// explicit roots as the child, without probing network or device paths.
#[cfg(windows)]
fn windows_program(name: &str, search: &[PathBuf], root: &Path) -> Result<String, String> {
    use std::path::Component;
    let program = Path::new(name);
    if name.contains([':', '"'])
        || program
            .components()
            .any(|c| !matches!(c, Component::CurDir | Component::Normal(_)))
    {
        return Err("Windows requires a tool name or workspace-relative executable".into());
    }
    let mut exe = program.to_path_buf();
    if exe.extension().is_none() {
        exe.set_extension("exe");
    }
    if !exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err("Windows requires an .exe program".into());
    }
    let roots = if program.components().count() > 1 {
        vec![root.to_owned()]
    } else {
        search.to_vec()
    };
    for dir in roots {
        let path = dir.join(&exe);
        if path.is_file() {
            let resolved =
                dunce::canonicalize(&path).map_err(|e| format!("resolve program: {e}"))?;
            if resolved.starts_with(&dir) {
                return super::utf8(&resolved);
            }
        }
    }
    Err("program not found in sandbox toolchain roots".into())
}

pub(super) fn command_line(
    argv: &[String],
    _search: &[PathBuf],
    _root: &Path,
) -> Result<String, String> {
    if argv.first().is_none_or(|arg| arg.trim().is_empty())
        || argv.iter().any(|arg| arg.contains('\0'))
    {
        return Err("expected non-empty program and NUL-free arguments".into());
    }
    #[cfg(windows)]
    {
        let mut args = vec![windows_arg(&windows_program(&argv[0], _search, _root)?)];
        args.extend(argv[1..].iter().map(|arg| windows_arg(arg)));
        Ok(args.join(" "))
    }
    #[cfg(not(windows))]
    {
        Ok(argv
            .iter()
            .map(|arg| posix_arg(arg))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_literal_and_preserve_empty_values() {
        assert_eq!(posix_arg("$(pwd); a'b"), "'$(pwd); a'\\''b'");
        assert_eq!(posix_arg(""), "''");
        assert_eq!(windows_arg(""), "\"\"");
        assert_eq!(windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(windows_arg("a b\\"), "\"a b\\\\\"");
        assert!(command_line(&[], &[], Path::new(".")).is_err());
        assert!(command_line(&["test".into(), "n\0ul".into()], &[], Path::new(".")).is_err());
    }
}
