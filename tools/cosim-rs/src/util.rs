//! Small things kernel.py gets from Python's standard library: pathlib's spelling of a path,
//! `Path.stem`, sha256 of a file, `git describe`, and where the repository is.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// `str(pathlib.Path(s))`: duplicate slashes and `.` components gone, no trailing slash,
/// exactly two leading slashes kept (POSIX), `.` for nothing.
pub fn py_path(s: &str) -> String {
    let root = if s.starts_with("//") && !s.starts_with("///") {
        "//"
    } else if s.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.is_empty() {
        return if root.is_empty() { ".".into() } else { root.into() };
    }
    format!("{}{}", root, parts.join("/"))
}

/// `pathlib.Path(s).stem`.
pub fn py_stem(s: &str) -> String {
    let p = py_path(s);
    let name = p.rsplit('/').next().unwrap_or("");
    let name = if name == "." { "" } else { name };
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

pub fn sha256_of(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The repository kernel.py lives in (`REPO`): the first ancestor of this executable holding
/// tools/cosim/kernel.py, else the one this crate was built in, else the working directory.
pub fn repo_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        for a in exe.ancestors().skip(1) {
            if a.join("tools/cosim/kernel.py").is_file() {
                return a.to_path_buf();
            }
        }
    }
    let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if built.join("tools/cosim/kernel.py").is_file() {
        return built.canonicalize().unwrap_or(built);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// `git describe --always --dirty` in the repository, or "unknown".
pub fn git_version(repo: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".into()
            } else {
                s
            }
        }
        Err(_) => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected from CPython 3.13 pathlib.
    #[test]
    fn paths_like_pathlib() {
        for (s, want) in [("run/", "run"), ("./run", "run"), ("a//b/./c", "a/b/c"), ("/x/../y", "/x/../y"), ("//x", "//x"), ("///x", "/x"), ("", "."), (".", ".")] {
            assert_eq!(py_path(s), want, "{s}");
        }
        for (s, want) in [("topo.yaml", "topo"), ("a/b.c.yaml", "b.c"), (".hidden", ".hidden"), ("x.", "x."), ("dir/", "dir")] {
            assert_eq!(py_stem(s), want, "{s}");
        }
    }
}
