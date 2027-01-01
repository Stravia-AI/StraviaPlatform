use super::{BTreeMap, Error, Result, valid_skill_path, valid_skill_slug};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path},
};

const UNSAFE: Error =
    Error::Failed("Cannot safely update skill files. Check paths, links and permissions.");

pub(super) struct Root {
    #[cfg(unix)]
    dir: File,
    #[cfg(windows)]
    dir: std::path::PathBuf,
}

impl Root {
    pub(super) fn open(root: &Path) -> Result<Self> {
        if root.as_os_str().is_empty() || root.components().any(|c| c == Component::ParentDir) {
            return Err(UNSAFE);
        }
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, open};
            use std::os::unix::fs::DirBuilderExt;
            // --dir 的祖先由用户选择，允许系统路径别名；拒绝根目录本身为链接。
            let root = root.components().collect::<std::path::PathBuf>();
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)
                .map_err(|_| UNSAFE)?;
            let dir = open(
                &root,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| UNSAFE)?;
            Ok(Self { dir: dir.into() })
        }
        #[cfg(windows)]
        Ok(Self {
            dir: root.to_owned(),
        })
    }

    pub(super) fn install(&self, slug: &str, files: &BTreeMap<String, String>) -> Result<usize> {
        if !valid_skill_slug(slug) || !files.keys().all(|name| valid_skill_path(name)) {
            return Err(UNSAFE);
        }
        let mut changed = 0;
        for (name, content) in files {
            let path = Path::new(slug).join(name);
            changed +=
                usize::from(update(&self.dir, &path, content.as_bytes()).map_err(|_| UNSAFE)?);
        }
        Ok(changed)
    }
}

fn same(file: File, content: &[u8]) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if metadata.len() != content.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(content.len());
    file.take(metadata.len() + 1).read_to_end(&mut bytes)?;
    Ok(Sha256::digest(&bytes) == Sha256::digest(content))
}

// 逐级持有目录描述符，检查、写入和原子替换都不重新解析父路径。
#[cfg(unix)]
fn update(root: &File, path: &Path, content: &[u8]) -> io::Result<bool> {
    use rustix::{
        fs::{self, AtFlags, Mode, OFlags},
        io::Errno,
    };
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = flags | OFlags::DIRECTORY | OFlags::RDONLY;
    let mut dir = root.try_clone()?;
    for component in path
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .components()
    {
        let Component::Normal(part) = component else {
            continue;
        };
        match fs::mkdirat(&dir, part, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        dir = fs::openat(&dir, part, directory, Mode::empty())?.into();
    }
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    match fs::openat(
        &dir,
        name,
        flags | OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(file) => {
            if same(file.into(), content)? {
                return Ok(false);
            }
        }
        Err(Errno::NOENT) => (),
        Err(e) => return Err(e.into()),
    }
    let tmp = format!(".stravia-{:032x}", rand::random::<u128>());
    let mut file = File::from(fs::openat(
        &dir,
        &tmp,
        flags | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        Mode::RUSR | Mode::WUSR,
    )?);
    if let Err(error) = file
        .write_all(content)
        .and_then(|()| fs::renameat(&dir, &tmp, &dir, name).map_err(Into::into))
    {
        fs::unlinkat(&dir, &tmp, AtFlags::empty())?;
        return Err(error);
    }
    Ok(true)
}

#[cfg(windows)]
fn update(root: &Path, relative: &Path, content: &[u8]) -> io::Result<bool> {
    let path = &root.join(relative);
    use std::{
        fs,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
    };
    // 以不共享 DELETE 的句柄固定父目录；拒绝 junction 等所有 reparse point。
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut held = Vec::new();
    let mut current = std::path::PathBuf::new();
    for component in parent.components() {
        current.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        match fs::create_dir(&current) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let dir = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(&current)?;
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        held.push(dir);
    }
    match crate::open_regular_file(path) {
        Ok((file, _)) => {
            if same(file, content)? {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content)?;
    tmp.persist(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(root: &Path, slug: &str, files: &BTreeMap<String, String>) -> Result<usize> {
        Root::open(root)?.install(slug, files)
    }

    #[test]
    fn incremental_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let save = |name: &str, value: &str| {
            install(dir.path(), "demo", &[(name.into(), value.into())].into())
        };
        assert_eq!(save("docs/file", "a").unwrap(), 1);
        assert_eq!(save("docs/file", "a").unwrap(), 0);
        assert_eq!(save("docs/file", "b").unwrap(), 1);
        for bad in [
            "../x",
            "/tmp/x",
            "a/../../x",
            r"..\x",
            "C:/x",
            "file:ads",
            "x//y",
        ] {
            assert!(save(bad, "x").is_err());
        }
        assert!(install(dir.path(), "../x", &BTreeMap::new()).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn pull_accepts_symlink_ancestors_but_not_links_inside_root() {
        use std::{fs, os::unix::fs::symlink};
        let tmp = tempfile::tempdir().unwrap();
        let actual = tmp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let link = tmp.path().join("link");
        symlink(&actual, &link).unwrap();
        let root = link.join("skills");
        let files = [("SKILL.md".into(), "safe".into())].into();
        assert_eq!(install(&root, "demo", &files).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(actual.join("skills/demo/SKILL.md")).unwrap(),
            "safe"
        );
        symlink(&actual, root.join("demo/docs")).unwrap();
        assert!(
            install(
                &root,
                "demo",
                &[("docs/escape".into(), "bad".into())].into()
            )
            .is_err()
        );
        assert!(!actual.join("escape").exists());
        assert!(install(&link, "demo", &files).is_err());
        let pinned = Root::open(&root).unwrap();
        fs::rename(&root, actual.join("original")).unwrap();
        fs::create_dir(&root).unwrap();
        assert_eq!(pinned.install("another", &files).unwrap(), 1);
        assert!(actual.join("original/another/SKILL.md").is_file());
        assert!(!root.join("another").exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_directory_and_file_symlinks() {
        use std::{fs, os::unix::fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("SKILL.md");
        fs::write(&file, "safe").unwrap();
        symlink(outside.path(), dir.path().join("link")).unwrap();
        fs::create_dir(dir.path().join("demo")).unwrap();
        symlink(&file, dir.path().join("demo/SKILL.md")).unwrap();
        for slug in ["link", "demo"] {
            assert!(
                install(
                    dir.path(),
                    slug,
                    &[("SKILL.md".into(), "bad".into())].into()
                )
                .is_err()
            );
        }
        assert_eq!(fs::read_to_string(file).unwrap(), "safe");
    }
}
