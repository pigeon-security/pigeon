//! Renders a branding consumer repository (such as the pigeon repository's own `site/`) to a
//! directory, as a deploy would, for a local preview:
//! `cargo run -p pigeon-capabilities --example branding --target x86_64-unknown-linux-gnu -- <repo> <out> [commit] [--as <template>]`.
//! Static files are copied as they are. `--as fly@1` renders the same repository as if its
//! `site.toml` named that template (its `template` line replaced), to preview `fly@1` from a
//! `branding@1` repository such as `site/`. See `docs/plans/branding.md` and
//! `docs/plans/fly-template.md`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pigeon_branding::{Input, render};

fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.insert(rel.to_string_lossy().into_owned());
        }
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut template = None;
    if let Some(i) = args.iter().position(|a| a == "--as") {
        if i + 1 >= args.len() {
            eprintln!("usage: branding <repo> <out> [commit] [--as <template>]");
            return ExitCode::FAILURE;
        }
        template = Some(args.remove(i + 1));
        args.remove(i);
    }
    let (Some(repo), Some(out)) = (args.first(), args.get(1)) else {
        eprintln!("usage: branding <repo> <out> [commit] [--as <template>]");
        return ExitCode::FAILURE;
    };
    let repo = PathBuf::from(repo);
    let out = PathBuf::from(out);
    let mut statics = BTreeSet::new();
    walk(&repo.join("static"), &repo.join("static"), &mut statics);
    let mut site_toml = fs::read_to_string(repo.join(".pigeon/site.toml")).unwrap_or_default();
    if let Some(t) = &template {
        site_toml = site_toml
            .lines()
            .map(|l| {
                if l.trim_start().starts_with("template") {
                    format!("template = \"{t}\"")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
    }
    let input = Input {
        site_toml,
        index: fs::read_to_string(repo.join("content/index.toml")).ok(),
        statics,
        commit: args.get(2).cloned().unwrap_or_else(|| "local".into()),
    };
    let site = match render(&input) {
        Ok(site) => site,
        Err(problems) => {
            for p in problems {
                eprintln!("{p}");
            }
            return ExitCode::FAILURE;
        }
    };
    let write = |path: &Path, bytes: &[u8]| {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, bytes)
    };
    for (path, (bytes, _)) in &site.files {
        if let Err(e) = write(&out.join(path), bytes) {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    for path in &site.statics {
        if let Err(e) =
            fs::read(repo.join("static").join(path)).and_then(|b| write(&out.join(path), &b))
        {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    println!(
        "{} {} ({}): {} files rendered, {} static",
        site.template,
        site.version,
        &site.digest[..12],
        site.files.len(),
        site.statics.len()
    );
    ExitCode::SUCCESS
}
