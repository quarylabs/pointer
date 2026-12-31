use pointer::Session;
use std::{io, path::Path};

#[cfg(not(target_os = "linux"))]
pub(super) fn session(_: &Path) -> io::Result<Session> {
    Err(io::Error::other("CSV fixtures require Linux openat2"))
}

#[cfg(target_os = "linux")]
pub(super) fn session(dir: &Path) -> io::Result<Session> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};

    const LIMIT: u64 = 4 * 1024 * 1024;
    let root = openat2(
        CWD,
        dir,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    Ok(Session::with_csv_reader(move |path| {
        let name = path
            .strip_prefix("{DATA_DIR}/csv/")
            .or_else(|| path.strip_prefix("data/csv/"))
            .ok_or("expected CSV fixture path")?;
        if !name.ends_with(".csv")
            || name.split('/').any(|part| {
                part.is_empty()
                    || part.starts_with('.')
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
            })
        {
            return Err("invalid CSV fixture path".into());
        }
        // Enforce containment during lookup, not with a check followed by a second open.
        let file = File::from(
            openat2(
                &root,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(|_| "cannot open CSV fixture")?,
        );
        let meta = file.metadata().map_err(|_| "cannot stat CSV fixture")?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT {
            return Err("expected small regular CSV fixture".into());
        }
        let mut text = String::new();
        file.take(LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(|_| "cannot read UTF-8 CSV fixture")?;
        if text.len() as u64 > LIMIT {
            return Err("CSV fixture too large".into());
        }
        Ok(text)
    }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{run, run_with};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_explicit_regular_csv_fixtures_are_readable() {
        let dir = std::env::temp_dir().join(format!("pointer-fixtures-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let root = dir.join("csv");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/a.csv"), "id,name\n1,Sam\n").unwrap();
        fs::write(dir.join("outside.csv"), "id\n2\n").unwrap();
        fs::write(root.join("other.txt"), "id\n2\n").unwrap();
        fs::write(root.join("invalid.csv"), [255]).unwrap();
        fs::File::create(root.join("large.csv"))
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
        fs::create_dir(root.join("folder.csv")).unwrap();
        symlink(&dir, root.join("link")).unwrap();
        symlink(dir.join("outside.csv"), root.join("direct.csv")).unwrap();
        fs::hard_link(dir.join("outside.csv"), root.join("hard.csv")).unwrap();

        let input =
            "query T reader\nselect name from read_csv('{DATA_DIR}/csv/nested/a.csv')\n----\nSam";
        assert_ne!(run(input).2, "PASS");
        let mut db = session(&root).unwrap();
        assert_eq!(run_with(input, db.connect()).2, "PASS");
        for path in [
            "data/csv/../outside.csv",
            "data/csv/link/outside.csv",
            "data/csv/direct.csv",
            "data/csv/hard.csv",
            "data/csv/folder.csv",
            "data/csv/invalid.csv",
            "data/csv/large.csv",
            "data/csv/other.txt",
            "data/csv/nested/*.csv",
            "data/csv//outside.csv",
            "https://example.org/data/csv/a.csv",
            "file:///outside.csv",
            "/outside.csv",
            "outside.csv",
        ] {
            assert!(
                db.execute_one(&format!("select * from read_csv('{path}')"))
                    .is_err(),
                "{path}"
            );
        }
        assert!(
            db.execute_one("copy (select 1) to 'data/csv/new.csv'")
                .is_err()
        );
        assert!(!root.join("new.csv").exists());
        assert_eq!(
            fs::read_to_string(root.join("nested/a.csv")).unwrap(),
            "id,name\n1,Sam\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
