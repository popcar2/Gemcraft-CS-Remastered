//! Writing files so that a crash or power cut never leaves half of one.

use std::io::Write;
use std::path::Path;

/// Write `data` to `path`: into a temporary file next to it, which takes
/// its place once its bytes are on the disk (without waiting for them, a
/// power cut soon after can leave the new name on an empty file).
pub fn write_whole(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    // (its own name for each process: two may write the same file)
    name.push(format!(".{}.gccs-tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let r = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(data)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_file_and_leaves_nothing_else() {
        let d = std::env::temp_dir().join(format!("gccs-files-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("save.dat");
        write_whole(&p, b"one").unwrap();
        write_whole(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        // a failed write leaves what was there, and no temporary file
        let dir = d.join("dir");
        std::fs::create_dir_all(dir.join("x")).unwrap();
        assert!(write_whole(&dir, b"three").is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
