use std::io::{Error, Result};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub struct Staged {
    _dir: tempfile::TempDir,
    runtime: PathBuf,
}

impl Staged {
    pub fn runtime(&self) -> &Path {
        &self.runtime
    }
}

pub fn stage(archive: &[u8], installed_runtime: &Path) -> Result<Staged> {
    let bundle = installed_runtime
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| Error::other("the runtime is not inside an app bundle"))?;
    let inside = installed_runtime
        .strip_prefix(bundle)
        .map_err(Error::other)?;
    let name = bundle
        .file_name()
        .ok_or_else(|| Error::other("the app bundle has no name"))?;
    let dir = tempfile::Builder::new()
        .prefix("tessera-next-build")
        .tempdir()?;
    let root = dir.path().join(name);
    let mut entries = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in entries.entries()? {
        let mut entry = entry?;
        let within: PathBuf = entry.path()?.components().skip(1).collect();
        if within
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(Error::other("the update holds a path outside its bundle"));
        }
        let to = root.join(within);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&to)?;
    }
    let runtime = root.join(inside);
    if !runtime.is_file() {
        return Err(Error::other(
            "the update has no runtime where this build has one",
        ));
    }
    Ok(Staged { _dir: dir, runtime })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut header, path, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn raw_path(path: &str) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        tar.append(&header, &b"x"[..]).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    const INSTALLED: &str = "/Applications/Tessera.app/Contents/MacOS/tessera-runtime";

    #[test]
    fn the_next_build_is_unpacked_with_its_runtime_where_this_build_has_one() {
        let bytes = archive(&[
            ("Tessera.app/Contents/Info.plist", b"plist"),
            (
                "Tessera.app/Contents/MacOS/tessera-runtime",
                b"next runtime",
            ),
        ]);
        let staged = stage(&bytes, Path::new(INSTALLED)).unwrap();
        assert!(
            staged
                .runtime()
                .ends_with("Tessera.app/Contents/MacOS/tessera-runtime")
        );
        assert_eq!(std::fs::read(staged.runtime()).unwrap(), b"next runtime");
        let dir = staged._dir.path().to_owned();
        drop(staged);
        assert!(!dir.exists());
    }

    #[test]
    fn an_update_that_cannot_stand_in_for_this_build_is_not_staged() {
        let no_runtime = archive(&[("Tessera.app/Contents/Info.plist", b"plist")]);
        assert!(stage(&no_runtime, Path::new(INSTALLED)).is_err());
        let with_runtime = archive(&[("Tessera.app/Contents/MacOS/tessera-runtime", b"r")]);
        assert!(stage(&with_runtime, Path::new("/usr/local/bin/tessera-runtime")).is_err());
        assert!(stage(b"not an archive", Path::new(INSTALLED)).is_err());
        let escapes = raw_path("Tessera.app/../../outside");
        assert!(stage(&escapes, Path::new(INSTALLED)).is_err());
    }
}
