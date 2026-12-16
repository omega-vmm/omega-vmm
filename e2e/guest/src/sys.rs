//! sysfs attributes and links, and programs run.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// The attribute `name` of the object at `dir`, without surrounding blanks.
pub(crate) fn attr(dir: &Path, name: &str) -> Result<String> {
    let path = dir.join(name);
    let value = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    Ok(value.trim().to_owned())
}

pub(crate) fn set_attr(dir: &Path, name: &str, value: &str) -> Result<()> {
    let path = dir.join(name);
    fs::write(&path, value).with_context(|| path.display().to_string())
}

/// The last component of where the link `name` in `dir` points.
pub(crate) fn link(dir: &Path, name: &str) -> Option<String> {
    let target = fs::read_link(dir.join(name)).ok()?;
    Some(target.file_name()?.to_str()?.to_owned())
}

/// Runs `program` with `args`, its output on the console.
pub(crate) fn run(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .context(program.to_owned())?;
    ensure!(status.success(), "{program} {}: {status}", args.join(" "));
    Ok(())
}

/// Runs `program` with `args`; what it wrote to standard output.
pub(crate) fn output(program: &str, args: &[&str]) -> Result<String> {
    let out = (Command::new(program).args(args))
        .stderr(Stdio::inherit())
        .output()
        .context(program.to_owned())?;
    let stdout = String::from_utf8(out.stdout)?;
    ensure!(
        out.status.success(),
        "{program} {}: {}",
        args.join(" "),
        stdout.trim()
    );
    Ok(stdout)
}

/// The names in directory `dir`, sorted; none if it is not there.
pub(crate) fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}
