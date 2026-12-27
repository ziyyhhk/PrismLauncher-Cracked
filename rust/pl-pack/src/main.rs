use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Datelike, Timelike};
use clap::{Parser, Subcommand};
use flate2::write::GzEncoder;
use flate2::Compression;
use walkdir::WalkDir;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(Parser)]
#[command(
    name = "pl-pack",
    version,
    about = "Packaging helpers for Prism Launcher portable builds"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    PackLinux { root: PathBuf, output: PathBuf },
    PackWindows { root: PathBuf, output: PathBuf },
    Verify { archive: PathBuf },
}

fn main() {
    let matches = Cli::parse().command;
    let result = match matches {
        Command::PackLinux { root, output } => pack_linux(&root, &output),
        Command::PackWindows { root, output } => pack_windows(&root, &output),
        Command::Verify { archive } => verify(&archive),
    };

    if let Err(error) = result {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

#[derive(Debug, Clone)]
enum Kind {
    Dir,
    File,
    SymlinkDir(PathBuf),
    Symlink(PathBuf),
    HardLink(PathBuf),
}

#[derive(Clone)]
struct Item {
    rel: PathBuf,
    kind: Kind,
}

fn posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

struct Collected {
    dirs: Vec<Item>,
    symlink_dirs: Vec<Item>,
    files: Vec<Item>,
    hardlinks: Vec<Item>,
    symlinks: Vec<Item>,
}

fn collect(root: &Path) -> Result<Collected> {
    let mut items = Vec::new();
    #[cfg(unix)]
    let mut hardlinks: HashMap<(u64, u64), PathBuf> = HashMap::new();

    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| {
            anyhow::anyhow!(
                "walking {}: {error}",
                display(error.path().unwrap_or_else(|| Path::new("?")))
            )
        })?;
        if entry.depth() == 0 {
            continue;
        }

        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("stripping prefix from {}", display(path)))?;
        let meta =
            fs::symlink_metadata(path).with_context(|| format!("metadata {}", display(path)))?;
        let file_type = meta.file_type();

        if file_type.is_symlink() {
            let target = fs::read_link(path)
                .with_context(|| format!("reading symlink {}", display(path)))?;
            let is_dir = fs::metadata(path)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
            items.push(Item {
                rel: rel.to_path_buf(),
                kind: if is_dir {
                    Kind::SymlinkDir(target)
                } else {
                    Kind::Symlink(target)
                },
            });
        } else if file_type.is_dir() {
            items.push(Item {
                rel: rel.to_path_buf(),
                kind: Kind::Dir,
            });
        } else if file_type.is_file() {
            #[cfg(unix)]
            {
                let key = (meta.dev(), meta.ino());
                if let Some(previous) = hardlinks.get(&key) {
                    items.push(Item {
                        rel: rel.to_path_buf(),
                        kind: Kind::HardLink(previous.clone()),
                    });
                    continue;
                }
                hardlinks.insert(key, rel.to_path_buf());
            }
            items.push(Item {
                rel: rel.to_path_buf(),
                kind: Kind::File,
            });
        }
    }

    let mut collected = Collected {
        dirs: Vec::new(),
        symlink_dirs: Vec::new(),
        files: Vec::new(),
        hardlinks: Vec::new(),
        symlinks: Vec::new(),
    };
    for item in items {
        match item.kind {
            Kind::Dir => collected.dirs.push(item),
            Kind::SymlinkDir(_) => collected.symlink_dirs.push(item),
            Kind::File => collected.files.push(item),
            Kind::HardLink(_) => collected.hardlinks.push(item),
            Kind::Symlink(_) => collected.symlinks.push(item),
        }
    }

    Ok(collected)
}

fn write_manifest(root: &Path, files: &[Item]) -> Result<()> {
    let mut entries: Vec<String> = files
        .iter()
        .map(|item| posix(&item.rel))
        .chain(std::iter::once("manifest.txt".to_string()))
        .collect();
    entries.sort();
    entries.dedup();

    let mut content = entries.join("\n");
    content.push('\n');
    fs::write(root.join("manifest.txt"), content)
        .with_context(|| format!("writing {}", root.join("manifest.txt").display()))?;
    Ok(())
}

fn temp_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    output.with_file_name(format!(".{name}.tmp.{}", std::process::id()))
}

fn finish_atomic(tmp: &Path, output: &Path) -> Result<()> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::rename(tmp, output)
        .with_context(|| format!("moving {} to {}", tmp.display(), output.display()))?;
    Ok(())
}

fn base_header(item: &Item) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_size(0);
    header.set_path(posix(&item.rel)).expect("valid tar path");
    header
}

fn apply_metadata(header: &mut tar::Header, meta: &fs::Metadata) {
    #[cfg(unix)]
    {
        header.set_mode(meta.mode() & 0o7777);
        header.set_mtime(meta.mtime().clamp(0, i64::MAX) as u64);
        header.set_uid(meta.uid() as u64);
        header.set_gid(meta.gid() as u64);
    }
    #[cfg(not(unix))]
    {
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
    }
}

fn append_dir(
    builder: &mut tar::Builder<GzEncoder<File>>,
    item: &Item,
    meta: &fs::Metadata,
) -> io::Result<()> {
    let mut header = base_header(item);
    apply_metadata(&mut header, meta);
    header.set_entry_type(tar::EntryType::Directory);
    header.set_cksum();
    builder.append(&header, io::empty())
}

fn append_symlink(
    builder: &mut tar::Builder<GzEncoder<File>>,
    item: &Item,
    target: &Path,
) -> io::Result<()> {
    let mut header = base_header(item);
    header.set_mode(0o777);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_link_name(target).expect("valid symlink target");
    header.set_cksum();
    builder.append(&header, io::empty())
}

fn append_hardlink(
    builder: &mut tar::Builder<GzEncoder<File>>,
    item: &Item,
    target: &Path,
) -> io::Result<()> {
    let mut header = base_header(item);
    header.set_mode(0o777);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_entry_type(tar::EntryType::Link);
    header.set_link_name(target).expect("valid hardlink target");
    header.set_cksum();
    builder.append(&header, io::empty())
}

fn append_file(
    builder: &mut tar::Builder<GzEncoder<File>>,
    root: &Path,
    item: &Item,
) -> io::Result<()> {
    let path = root.join(&item.rel);
    let meta = fs::metadata(&path)?;
    let mut header = base_header(item);
    apply_metadata(&mut header, &meta);
    header.set_size(meta.len());
    header.set_cksum();
    let file = File::open(&path)?;
    builder.append(&header, file)
}

pub fn pack_linux(root: &Path, output: &Path) -> Result<()> {
    let root = fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let mut collected = collect(&root)?;
    if !collected
        .files
        .iter()
        .any(|item| item.rel == Path::new("manifest.txt"))
    {
        collected.files.push(Item {
            rel: PathBuf::from("manifest.txt"),
            kind: Kind::File,
        });
    }
    let mut manifest_files = collected.files.clone();
    manifest_files.extend(collected.hardlinks.iter().cloned());
    write_manifest(&root, &manifest_files)?;

    let tmp = temp_path(output);
    let result = (|| -> Result<()> {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);

        for item in &collected.dirs {
            let meta = fs::metadata(root.join(&item.rel))?;
            append_dir(&mut builder, item, &meta)?;
        }
        for item in &collected.symlink_dirs {
            let target = match &item.kind {
                Kind::SymlinkDir(target) => target,
                _ => unreachable!(),
            };
            append_symlink(&mut builder, item, target)?;
        }
        for item in &collected.files {
            append_file(&mut builder, &root, item)?;
        }
        for item in &collected.hardlinks {
            let target = match &item.kind {
                Kind::HardLink(target) => target,
                _ => unreachable!(),
            };
            append_hardlink(&mut builder, item, target)?;
        }
        for item in &collected.symlinks {
            let target = match &item.kind {
                Kind::Symlink(target) => target,
                _ => unreachable!(),
            };
            append_symlink(&mut builder, item, target)?;
        }

        let encoder = builder.into_inner()?;
        let file = encoder.finish()?;
        drop(file);
        finish_atomic(&tmp, output)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn zip_datetime(meta: &fs::Metadata) -> Result<zip::DateTime> {
    let modified = meta.modified().context("reading file modification time")?;
    let now: chrono::DateTime<chrono::Utc> = modified.into();
    let naive = now.naive_utc();
    let datetime = zip::DateTime::from_date_and_time(
        naive.year() as u16,
        naive.month() as u8,
        naive.day() as u8,
        naive.hour() as u8,
        naive.minute() as u8,
        naive.second() as u8,
    )
    .map_err(|error| anyhow::anyhow!("invalid zip timestamp: {error}"))?;
    Ok(datetime)
}

fn zip_options(meta: &fs::Metadata) -> Result<zip::write::SimpleFileOptions> {
    Ok(zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(6))
        .last_modified_time(zip_datetime(meta)?))
}

pub fn pack_windows(root: &Path, output: &Path) -> Result<()> {
    let root = fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let mut collected = collect(&root)?;
    if !collected
        .files
        .iter()
        .any(|item| item.rel == Path::new("manifest.txt"))
    {
        collected.files.push(Item {
            rel: PathBuf::from("manifest.txt"),
            kind: Kind::File,
        });
    }
    let mut manifest_files = collected.files.clone();
    manifest_files.extend(collected.hardlinks.iter().cloned());
    write_manifest(&root, &manifest_files)?;

    let tmp = temp_path(output);
    let result = (|| -> Result<()> {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut writer = zip::ZipWriter::new(file);

        for item in &collected.dirs {
            let meta = fs::metadata(root.join(&item.rel))?;
            let options = zip_options(&meta)?.unix_permissions(0o40755);
            writer.start_file(posix(&item.rel), options)?;
        }
        for item in &collected.symlink_dirs {
            let meta = fs::symlink_metadata(root.join(&item.rel))?;
            let options = zip_options(&meta)?.unix_permissions(0o120777);
            let target = match &item.kind {
                Kind::SymlinkDir(target) => target,
                _ => unreachable!(),
            };
            writer.start_file(posix(&item.rel), options)?;
            writer.write_all(target.to_string_lossy().as_bytes())?;
        }
        for item in &collected.files {
            let path = root.join(&item.rel);
            let meta = fs::metadata(&path)?;
            let options = zip_options(&meta)?;
            writer.start_file(posix(&item.rel), options)?;
            io::copy(&mut File::open(&path)?, &mut writer)?;
        }
        for item in &collected.hardlinks {
            let path = root.join(&item.rel);
            let meta = fs::metadata(&path)?;
            let options = zip_options(&meta)?;
            writer.start_file(posix(&item.rel), options)?;
            io::copy(&mut File::open(&path)?, &mut writer)?;
        }
        for item in &collected.symlinks {
            let meta = fs::symlink_metadata(root.join(&item.rel))?;
            let options = zip_options(&meta)?.unix_permissions(0o120777);
            let target = match &item.kind {
                Kind::Symlink(target) => target,
                _ => unreachable!(),
            };
            writer.start_file(posix(&item.rel), options)?;
            writer.write_all(target.to_string_lossy().as_bytes())?;
        }

        let file = writer.finish()?;
        drop(file);
        finish_atomic(&tmp, output)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn parse_manifest(content: &str) -> Vec<String> {
    let mut entries: Vec<String> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    entries.sort();
    entries.dedup();
    entries
}

fn read_manifest_from_zip(archive: &mut zip::ZipArchive<File>) -> Result<Vec<String>> {
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).context("reading zip entry")?;
        if entry.name() == "manifest.txt" {
            let mut content = String::new();
            entry
                .read_to_string(&mut content)
                .context("reading manifest.txt")?;
            return Ok(parse_manifest(&content));
        }
    }
    Err(anyhow::anyhow!("manifest.txt not found in archive"))
}

pub fn verify(archive: &Path) -> Result<()> {
    let lower = archive.to_string_lossy().to_lowercase();
    let (listed, actual) = if lower.ends_with(".zip") {
        let file = File::open(archive).context("opening archive")?;
        let mut archive = zip::ZipArchive::new(file).context("reading zip archive")?;
        let listed = read_manifest_from_zip(&mut archive)?;
        let mut actual = Vec::new();

        for index in 0..archive.len() {
            let entry = archive.by_index(index).context("reading zip entry")?;
            let mode = entry.unix_mode().unwrap_or(0);
            if entry.name().ends_with('/') || mode & 0o170000 == 0o040000 {
                continue;
            }
            if mode & 0o170000 == 0o120000 {
                continue;
            }
            if entry.name() == "manifest.txt" {
                continue;
            }
            actual.push(entry.name().to_string());
        }

        let prefixes: Vec<String> = actual
            .iter()
            .filter_map(|name| name.find('/').map(|index| name[..index].to_string()))
            .collect();
        actual.retain(|name| !prefixes.iter().any(|prefix| prefix == name));

        (listed, actual)
    } else {
        let file = File::open(archive).context("opening archive")?;
        let decoder = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(decoder);
        let mut listed = Vec::new();
        let mut actual = Vec::new();

        for entry in archive.entries().context("reading tar entries")? {
            let mut entry = entry.context("reading tar entry")?;
            let path = entry
                .path()
                .context("reading tar path")?
                .to_string_lossy()
                .into_owned();
            let entry_type = entry.header().entry_type();
            if entry_type == tar::EntryType::Directory || entry_type == tar::EntryType::Symlink {
                continue;
            }
            if path == "manifest.txt" {
                let mut content = String::new();
                entry
                    .read_to_string(&mut content)
                    .context("reading manifest.txt")?;
                listed = parse_manifest(&content);
            } else {
                actual.push(path);
            }
        }

        if listed.is_empty() {
            return Err(anyhow::anyhow!("manifest.txt not found in archive"));
        }
        (listed, actual)
    };

    let mut listed = listed;
    listed.retain(|entry| entry != "manifest.txt");

    let missing: Vec<String> = listed
        .iter()
        .filter(|entry| !actual.iter().any(|existing| existing == *entry))
        .cloned()
        .collect();
    let extra: Vec<String> = actual
        .iter()
        .filter(|entry| !listed.iter().any(|candidate| candidate == *entry))
        .cloned()
        .collect();

    if missing.is_empty() && extra.is_empty() {
        println!(
            "OK: {} files verified in {}",
            actual.len(),
            archive.display()
        );
        Ok(())
    } else {
        let mut details = Vec::new();
        if !missing.is_empty() {
            details.push(format!("missing from manifest: {}", missing.join(", ")));
        }
        if !extra.is_empty() {
            details.push(format!("not in manifest: {}", extra.join(", ")));
        }
        Err(anyhow::anyhow!("manifest mismatch: {}", details.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, MetadataExt};

    fn sample_tree(root: &Path) {
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("share/app")).unwrap();
        fs::write(root.join("bin/prismlauncher"), "binary").unwrap();
        fs::write(root.join("share/app/readme.txt"), "hello").unwrap();
        fs::write(root.join("manifest.txt"), "stale").unwrap();
        symlink("bin/prismlauncher", root.join("bin/launcher-link")).unwrap();
        symlink("share", root.join("share-link")).unwrap();
        #[cfg(unix)]
        fs::hard_link(
            root.join("bin/prismlauncher"),
            root.join("bin/prismlauncher-hard"),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linux_archive_roundtrips_files_symlinks_and_hardlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("portable");
        fs::create_dir_all(&root).unwrap();
        sample_tree(&root);

        let output = temp.path().join("portable.tar.gz");
        pack_linux(&root, &output).unwrap();
        verify(&output).unwrap();

        let extract = temp.path().join("extract");
        fs::create_dir_all(&extract).unwrap();
        let file = File::open(&output).unwrap();
        let decoder = flate2::read::GzDecoder::new(file);
        tar::Archive::new(decoder).unpack(&extract).unwrap();

        assert_eq!(
            fs::read_to_string(extract.join("bin/prismlauncher")).unwrap(),
            "binary"
        );
        assert_eq!(
            fs::read_to_string(extract.join("share/app/readme.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_link(extract.join("bin/launcher-link")).unwrap(),
            PathBuf::from("bin/prismlauncher")
        );
        assert_eq!(
            fs::read_link(extract.join("share-link")).unwrap(),
            PathBuf::from("share")
        );

        let target = fs::metadata(extract.join("bin/prismlauncher")).unwrap();
        let hard_link = fs::metadata(extract.join("bin/prismlauncher-hard")).unwrap();
        assert_eq!(target.ino(), hard_link.ino());
        assert_eq!(target.dev(), hard_link.dev());
    }

    #[test]
    fn windows_archive_roundtrips_files_and_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("portable");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("bin/app.exe"), "MZ").unwrap();
        fs::write(root.join("data/config.json"), "{}").unwrap();

        let output = temp.path().join("portable.zip");
        pack_windows(&root, &output).unwrap();
        verify(&output).unwrap();

        let file = File::open(&output).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name("bin/app.exe").unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        assert_eq!(content, "MZ");
        drop(entry);

        let mut manifest = String::new();
        archive
            .by_name("manifest.txt")
            .unwrap()
            .read_to_string(&mut manifest)
            .unwrap();
        assert!(manifest.lines().any(|line| line == "bin/app.exe"));
        assert!(manifest.lines().any(|line| line == "manifest.txt"));
    }
}
