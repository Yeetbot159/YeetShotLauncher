//! A commit's source: Forgejo's archive of that exact commit (`<repository's API>/archive/<40 hex>.tar.gz`: git
//! archive's tar, gzipped, one folder holding the tracked files, the commit in its pax global header's `comment`), or
//! one another program made the same way (a stack of pull requests, merged), checked and unpacked: the archive must
//! name the commit asked for; plain files and folders only (a link, a device, anything else refused); each path, its
//! top folder taken off, relative and inside the folder; no path twice; and no more than [`MAX_UNPACKED`] bytes.

use crate::Host;
use crate::archive::{Reader, executable};
use crate::install::made;
use crate::paths::{long, member_ok};
use std::io::BufReader;
use std::path::Path;

/// YeetShot's repository on GitHub (`<it>/archive/<commit>.tar.gz` is the archive, served for a commit).
pub const REPOSITORY: &str = "https://github.com/Yeetbot159/Yeetshot";
/// The largest archive taken (Longshot's is about 25 MB).
pub const MAX_ARCHIVE: u64 = 128 << 20;
/// The most an archive may unpack to (a gzip bomb stops here; Longshot's tree is about 150 MB).
pub const MAX_UNPACKED: u64 = 2 << 30;
/// Beside an unpacked source: the commit and the archive's SHA-256, written last.
pub const MARK: &str = ".from-source-commit";
/// The source's files that make it one built here: a Rust builder, and a tools.lock that names what compiles it.
const NEEDED: [&str; 4] = ["Cargo.toml", "Cargo.lock", "tools.lock", "builder/crates/longshot-builder/Cargo.toml"];

/// Whether `s` is a commit's full hash: 40 hex digits.
pub fn is_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The archive's address for `commit` in the repository at `base` (https only).
pub fn archive_url(base: &str, commit: &str) -> Result<String, String> {
    let base = base.trim().trim_end_matches('/');
    if !base.starts_with("https://") || base.contains(char::is_whitespace) {
        return Err(format!("{base}: an https:// address of the repository"));
    }
    Ok(format!("{base}/archive/{}.tar.gz", commit.to_ascii_lowercase()))
}

/// The commit unpacked in `src` from the archive with this SHA-256, if it is whole.
pub fn unpacked(src: &Path, archive_sha256: &str) -> Option<String> {
    let mark = std::fs::read_to_string(src.join(MARK)).ok()?;
    let (commit, sha) = mark.trim().split_once(' ')?;
    (sha == archive_sha256 && is_commit(commit)).then(|| commit.to_string())
}

/// The archive at `archive`, of this SHA-256, unpacked in `src` (replaced whole, unless it holds these very bytes
/// already): the commit it names, which must be `want` when given.
pub fn place(
    archive: &Path,
    archive_sha256: &str,
    want: Option<&str>,
    src: &Path,
    host: &dyn Host,
) -> Result<String, String> {
    let is_wanted = |c: &str| want.is_none_or(|w| w.eq_ignore_ascii_case(c));
    if let Some(commit) = unpacked(src, archive_sha256).filter(|c| is_wanted(c)) {
        return Ok(commit);
    }
    let size = std::fs::metadata(archive).map_err(|e| format!("{}: {e}", archive.display()))?.len();
    if size > MAX_ARCHIVE {
        return Err(format!("{} is larger than {} MB.", archive.display(), MAX_ARCHIVE >> 20));
    }
    let mut commit = String::new();
    made(src, |part| {
        commit = read_into(archive, part, host)?;
        if !is_wanted(&commit) {
            return Err(format!("The commit's source is not of the commit it was asked for: it is {}.", &commit[..8]));
        }
        std::fs::write(part.join(MARK), format!("{commit} {archive_sha256}\n")).map_err(|e| e.to_string())
    })?;
    Ok(commit)
}

fn read_into(archive: &Path, dir: &Path, host: &dyn Host) -> Result<String, String> {
    let bad = |e: String| format!("The commit's source can't be read: {e}.");
    let file = std::fs::File::open(archive).map_err(|e| bad(e.to_string()))?;
    let gz = flate2::read::GzDecoder::new(BufReader::with_capacity(1 << 20, file));
    let mut t = Reader::new(BufReader::with_capacity(1 << 20, gz));
    let (mut files, mut bytes) = (0u64, 0u64);
    while let Some(e) = t.next().map_err(bad)? {
        host.go_on()?;
        if e.kind == b'5' {
            t.skip(e.size).map_err(bad)?;
            continue;
        }
        if e.kind != b'0' {
            return Err(format!("The commit's source holds what is not a file: {}.", e.name));
        }
        let Some((_, rel)) = e.name.split_once('/').filter(|(_, rel)| member_ok(rel) && *rel != MARK) else {
            return Err(format!("The commit's source names a file outside its folder: {}.", e.name));
        };
        bytes = bytes.saturating_add(e.size);
        if bytes > MAX_UNPACKED {
            return Err(format!("The commit's source unpacks to more than {} GB.", MAX_UNPACKED >> 30));
        }
        let out = long(&dir.join(rel));
        if std::fs::symlink_metadata(&out).is_ok() {
            return Err(format!("The commit's source holds {rel} twice."));
        }
        let at = |e: std::io::Error| format!("{}: {e}", out.display());
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(at)?;
        }
        t.copy_to(e.size, &mut std::fs::File::create(&out).map_err(at)?).map_err(bad)?;
        executable(&out, e.mode & 0o100 != 0)?;
        files += 1;
    }
    // (to the end, whose check says the archive is whole)
    std::io::copy(&mut t.r, &mut std::io::sink()).map_err(|e| bad(e.to_string()))?;
    let named = t.globals.iter().rev().find(|(k, _)| k == "comment").map(|(_, v)| v.trim().to_ascii_lowercase());
    let commit = named
        .filter(|c| is_commit(c))
        .ok_or("The commit's source names no commit (it is not a git archive of one).")?;
    if files == 0 {
        return Err("The commit's source is empty.".into());
    }
    Ok(commit)
}

/// What makes the source at `src` older than what builds one here, when it is: a file it lacks, or a tool its tools.lock
/// does not name. One whose tools.lock can't be read is not told old from new: `lock::load` says what is wrong.
pub fn too_old(src: &Path) -> Option<String> {
    if let Some(f) = NEEDED.iter().find(|f| !src.join(f).is_file()) {
        return Some(format!("{f} is not in it"));
    }
    let lock = crate::lock::load(&src.join("tools.lock")).ok()?;
    let missing = crate::lock::missing(&lock, crate::SYSTEM);
    (!missing.is_empty()).then(|| format!("its tools.lock names no {}", missing.join(", ")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::archive::tests::{Item, packed, scratch, tar_of};

    const C: &str = "72beb786419f0123456789abcdef0123456789ab";

    fn pax_comment(commit: &str) -> Vec<u8> {
        let rec = format!(" comment={commit}\n");
        format!("{}{rec}", rec.len() + 2).into_bytes()
    }

    fn try_place(d: &Path, items: &[Item<'_>], want: Option<&str>) -> Result<String, String> {
        let a = d.join("a.tar.gz");
        std::fs::write(&a, packed(".tar.gz", &tar_of(items))).unwrap();
        let sha = crate::archive::sha256_file(&a).unwrap().0;
        place(&a, &sha, want, &d.join("src"), &crate::Quiet)
    }

    #[test]
    fn a_commit_s_archive_is_unpacked_without_its_top_folder() {
        let d = scratch("source");
        let c = pax_comment(C);
        let items: &[Item<'_>] = &[
            ("pax_global_header", b'g', &c, 0o666),
            ("longshot/", b'5', b"", 0o775),
            ("longshot/Cargo.toml", b'0', b"[workspace]\n", 0o664),
            ("longshot/scripts/x.sh", b'0', b"#!/bin/sh\n", 0o775),
        ];
        assert_eq!(try_place(&d, items, Some(&C.to_uppercase())).unwrap(), C);
        assert_eq!(std::fs::read(d.join("src/Cargo.toml")).unwrap(), b"[workspace]\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| std::fs::metadata(d.join("src").join(p)).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode("scripts/x.sh"), mode("Cargo.toml")), (0o755, 0o644));
        }
        // (the same bytes: kept as it is; other bytes: replaced whole, never merged into)
        std::fs::write(d.join("src/stale"), b"x").unwrap();
        assert_eq!(try_place(&d, items, Some(C)).unwrap(), C);
        assert!(d.join("src/stale").exists());
        try_place(&d, &items[..3], None).unwrap();
        assert!(!d.join("src/stale").exists() && !d.join("src/scripts").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_source_that_is_not_one_is_refused_and_nothing_of_it_is_left() {
        let d = scratch("source-bad");
        let c = pax_comment(C);
        let g: Item<'_> = ("pax_global_header", b'g', &c, 0o666);
        let file: Item<'_> = ("l/a", b'0', b"a", 0o644);
        let cases: Vec<(Vec<Item<'_>>, &str)> = vec![
            (vec![file], "names no commit"),
            (vec![("pax_global_header", b'g', b"18 comment=abcdef\n", 0o666), file], "names no commit"),
            (vec![g, ("l/link", b'2', b"a", 0o777)], "not a file"),
            (vec![g, ("l/hard", b'1', b"a", 0o644)], "not a file"),
            (vec![g, ("l/dev", b'3', b"", 0o644)], "not a file"),
            (vec![g, ("l/../x", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("l//x", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("l/./x", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("l/a\\..\\x", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("l/C:x", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("l/.from-source-commit", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, ("top", b'0', b"x", 0o644)], "outside its folder"),
            (vec![g, file, file], "twice"),
            (vec![g, ("l/", b'5', b"", 0o755)], "empty"),
        ];
        for (items, why) in cases {
            let e = try_place(&d, &items, None).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
            let left: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["a.tar.gz"], "{why}: nothing left");
        }
        let e = try_place(&d, &[g, file], Some(&"0".repeat(40))).unwrap_err();
        assert!(e.contains("not of the commit it was asked for"), "{e}");
        std::fs::write(d.join("junk.tar.gz"), b"not gzip").unwrap();
        assert!(place(&d.join("junk.tar.gz"), "x", None, &d.join("src"), &crate::Quiet).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_archive_cut_short_is_refused_wherever_it_is_cut() {
        let d = scratch("source-cut");
        let c = pax_comment(C);
        let items: &[Item<'_>] =
            &[("pax_global_header", b'g', &c, 0o666), ("l/a", b'0', &[b'a'; 700], 0o644), ("l/b", b'0', b"b", 0o644)];
        let tar = tar_of(items);
        let whole = packed(".tar.gz", &tar);
        // (the gzip cut before its end; a tar, its gzip whole, cut inside a header)
        for bytes in [whole[..whole.len() - 4].to_vec(), packed(".tar.gz", &tar[..512 + 512 + 512 + 1024 + 100])] {
            let a = d.join("a.tar.gz");
            std::fs::write(&a, &bytes).unwrap();
            let sha = crate::archive::sha256_file(&a).unwrap().0;
            assert!(place(&a, &sha, Some(C), &d.join("src"), &crate::Quiet).is_err());
            assert!(!d.join("src").exists());
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_source_older_than_what_builds_one_says_what_it_lacks() {
        let d = scratch("source-old");
        assert!(too_old(&d).unwrap().contains("Cargo.toml"));
        for f in NEEDED {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), b"").unwrap();
        }
        assert!(too_old(&d).unwrap().contains("rust"), "a tools.lock before Rust was in it");
        std::fs::write(d.join("tools.lock"), b"tool x\n").unwrap();
        assert_eq!(too_old(&d), None, "one that can't be read is the load's to say");
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(too_old(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).as_deref(), tree_s_own());
    }

    /// (this tree's own files, when this is Longshot's checkout and not a copy elsewhere: not too old)
    fn tree_s_own() -> Option<&'static str> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tools.lock");
        if root.is_file() { None } else { Some("Cargo.toml is not in it") }
    }

    #[test]
    fn commits_and_addresses() {
        assert!(is_commit(C) && is_commit(&C.to_uppercase()));
        assert!(!is_commit(&C[..39]) && !is_commit(&format!("{}g", &C[..39])));
        assert_eq!(archive_url(&format!("{REPOSITORY}/"), C).unwrap(), format!("{REPOSITORY}/archive/{C}.tar.gz"));
        assert!(archive_url("http://git.magicbean.dev/x", C).is_err(), "https only");
        assert!(archive_url("https://x y", C).is_err());
    }
}
