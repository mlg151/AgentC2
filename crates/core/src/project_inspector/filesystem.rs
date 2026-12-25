use std::{
    collections::BTreeSet,
    fs::{File, Metadata, Permissions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
};

use rustix::{
    fs::{
        AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, flock, linkat, mkdirat, open, openat,
        renameat, statat, unlinkat,
    },
    io::Errno,
};

use super::{
    PROJECT_GUIDANCE, PROJECT_MAX_BYTES, PROJECT_MCP, PROJECT_SKILL_ROOTS, ProjectFileEntry,
    ProjectInspectRequest, ProjectInspectResult, ProjectSaveRequest, ProjectSaveResult,
    redact_project_content, sha256_hex, validate_project_dir, validate_project_edit,
    validate_project_file,
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const CHANGED: &str = "Project file changed remotely; reload before saving";
const READ_ONLY: &str = "Project files with hidden content are read-only";

// Every descendant is opened relative to an already verified directory.
// A path substitution cannot redirect a read or replacement through a link.
fn descend(directory: &File, path: &str, create: bool) -> Result<Option<File>, String> {
    let mut directory =
        File::from(openat(directory, ".", DIRECTORY, Mode::empty()).map_err(|e| e.to_string())?);
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let child = match openat(&directory, name, DIRECTORY, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&directory, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => (),
                    Err(error) => {
                        return Err(format!("Could not create project directory: {error}"));
                    }
                }
                openat(&directory, name, DIRECTORY, Mode::empty())
            }
            Err(Errno::NOENT) => return Ok(None),
            result => result,
        };
        directory = File::from(child.map_err(|e| format!("Unsafe project directory: {e}"))?);
    }
    Ok(Some(directory))
}

fn open_project(path: &str) -> Result<File, String> {
    validate_project_dir(path)?;
    let root = File::from(open("/", DIRECTORY, Mode::empty()).map_err(|e| e.to_string())?);
    descend(&root, path, false)?.ok_or_else(|| "Project directory is unavailable".into())
}

fn regular_metadata(file: &File, path: &str) -> Result<Metadata, String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("Stat failed for {path}: {e}"))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(format!("Unsafe project file: {path}"));
    }
    if meta.len() > PROJECT_MAX_BYTES as u64 {
        return Err(format!("Project file {path} exceeds maximum size"));
    }
    Ok(meta)
}

fn open_file(directory: &File, name: &str) -> Result<Option<File>, String> {
    let file = match openat(directory, name, READ_FILE, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(format!("Failed to open {name}: {error}")),
    };
    regular_metadata(&file, name)?;
    Ok(Some(file))
}

fn read_file(file: &File, name: &str) -> Result<Vec<u8>, String> {
    regular_metadata(file, name)?;
    let mut bytes = Vec::new();
    file.take(PROJECT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Read failed for {name}: {e}"))?;
    regular_metadata(file, name)?;
    if bytes.len() > PROJECT_MAX_BYTES {
        return Err(format!("Project file {name} exceeds maximum size"));
    }
    Ok(bytes)
}

/// Keep the first 100 valid paths in order, independent of the filesystem's
/// enumeration order. Linked or missing skill files are not offered.
fn discover_skills(root: &File, base: &str) -> Result<BTreeSet<String>, String> {
    let mut selected = BTreeSet::new();
    let Some(directory) = descend(root, base, false)? else {
        return Ok(selected);
    };
    let entries = Dir::read_from(&directory).map_err(|e| format!("Could not list {base}: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Could not list {base}: {e}"))?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let path = format!("{base}/{name}/SKILL.md");
        if validate_project_file(&path).is_err()
            || (selected.len() == 100 && selected.last().is_some_and(|last| last < &path))
        {
            continue;
        }
        let Ok(skill) = openat(&directory, name, DIRECTORY, Mode::empty()) else {
            continue;
        };
        if statat(&skill, "SKILL.md", AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1
        }) {
            selected.insert(path);
            if selected.len() > 100 {
                selected.pop_last();
            }
        }
    }
    Ok(selected)
}

pub fn inspect_local_project(req: &ProjectInspectRequest) -> Result<ProjectInspectResult, String> {
    let root = open_project(&req.project)?;
    let targets = if let Some(path) = &req.path {
        validate_project_file(path)?;
        vec![path.clone()]
    } else {
        let mut targets: Vec<String> = PROJECT_GUIDANCE
            .iter()
            .chain(PROJECT_MCP)
            .map(|name| (*name).to_owned())
            .collect();
        for base in PROJECT_SKILL_ROOTS {
            targets.extend(discover_skills(&root, base)?);
        }
        targets.sort();
        targets
    };
    let mut bytes_read = 0;
    let mut files = Vec::with_capacity(targets.len());
    for path in targets {
        let kind = validate_project_file(&path)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
        let file = match descend(&root, parent, false)? {
            Some(directory) => open_file(&directory, name)?,
            None => None,
        };
        let exists = file.is_some();
        let (revision, content, redacted) = if let Some(file) = file {
            let bytes = read_file(&file, &path)?;
            bytes_read += bytes.len();
            if bytes_read > 3_000_000 {
                return Err("Inspector read limit exceeded".into());
            }
            let revision = sha256_hex(&bytes);
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("Project file {path} is not valid UTF-8"))?;
            let (content, redacted) = redact_project_content(&path, &text)?;
            (revision, content, redacted)
        } else {
            (sha256_hex(b"missing"), String::new(), false)
        };
        files.push(ProjectFileEntry {
            path,
            kind,
            exists,
            revision: Some(revision),
            content: Some(content),
            redacted,
        });
    }
    Ok(ProjectInspectResult {
        host_id: req.host_id.clone(),
        project: req.project.clone(),
        files,
    })
}

fn same_file(first: &File, second: &File) -> Result<bool, String> {
    let first = first.metadata().map_err(|e| e.to_string())?;
    let second = second.metadata().map_err(|e| e.to_string())?;
    Ok(first.dev() == second.dev() && first.ino() == second.ino())
}

fn check_parent(project: &str, path: &str, reviewed: &File) -> Result<(), String> {
    let directory = descend(&open_project(project)?, path, false)?.ok_or(CHANGED)?;
    if !same_file(&directory, reviewed)? {
        return Err(CHANGED.into());
    }
    Ok(())
}

struct StagedFile<'a> {
    directory: &'a File,
    name: String,
    file: File,
    needs_cleanup: bool,
}

impl<'a> StagedFile<'a> {
    fn new(directory: &'a File) -> Result<Self, String> {
        let name = format!(".agentc2-inspector-{}.tmp", uuid::Uuid::new_v4());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = openat(directory, &name, flags, Mode::from_bits_truncate(0o600))
            .map_err(|e| format!("Failed to stage project edit: {e}"))?;
        Ok(Self {
            directory,
            name,
            file: File::from(fd),
            needs_cleanup: true,
        })
    }

    fn publish(&mut self, name: &str, replacing: bool) -> Result<(), String> {
        let staged = open_file(self.directory, &self.name)?.ok_or(CHANGED)?;
        if !same_file(&staged, &self.file)? {
            return Err(CHANGED.into());
        }
        if replacing {
            renameat(self.directory, &self.name, self.directory, name)
                .map_err(|e| format!("Failed to replace project file: {e}"))?;
        } else {
            // Another writer may have created this path since review. Link
            // the staged inode into place without replacing an existing entry.
            linkat(
                self.directory,
                &self.name,
                self.directory,
                name,
                AtFlags::empty(),
            )
            .map_err(|e| {
                if e == Errno::EXIST {
                    CHANGED.into()
                } else {
                    format!("Failed to create project file: {e}")
                }
            })?;
            unlinkat(self.directory, &self.name, AtFlags::empty())
                .map_err(|e| format!("Could not confirm cleanup after publishing; reload: {e}"))?;
        }
        self.needs_cleanup = false;
        Ok(())
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if self.needs_cleanup {
            let _ = unlinkat(self.directory, &self.name, AtFlags::empty());
        }
    }
}

pub fn save_local_project_file_guarded(
    req: &ProjectSaveRequest,
    authorize: impl Fn() -> Result<(), String>,
) -> Result<ProjectSaveResult, String> {
    validate_project_edit(req)?;
    authorize()?;
    let root = open_project(&req.project)?;
    let (parent, name) = req.path.rsplit_once('/').unwrap_or(("", &req.path));
    let parent_dir = match descend(&root, parent, false)? {
        Some(directory) => directory,
        None if req.revision == sha256_hex(b"missing") => {
            descend(&root, parent, true)?.ok_or(CHANGED)?
        }
        None => return Err(CHANGED.into()),
    };

    let previous = open_file(&parent_dir, name)?;
    let mut permissions = Permissions::from_mode(0o600);
    if let Some(file) = &previous {
        flock(file, FlockOperation::LockExclusive)
            .map_err(|e| format!("Failed to lock project file: {e}"))?;
        let bytes = read_file(file, name)?;
        if sha256_hex(&bytes) != req.revision {
            return Err(CHANGED.into());
        }
        let current = String::from_utf8(bytes).map_err(|_| "Project file is not valid UTF-8")?;
        if redact_project_content(&req.path, &current)?.1 {
            return Err(READ_ONLY.into());
        }
        permissions = Permissions::from_mode(regular_metadata(file, name)?.mode() & 0o777);
    } else if req.revision != sha256_hex(b"missing") {
        return Err(CHANGED.into());
    }

    let mut staged = StagedFile::new(&parent_dir)?;
    staged
        .file
        .write_all(req.content.as_bytes())
        .map_err(|e| format!("Failed to write project edit: {e}"))?;
    staged
        .file
        .set_permissions(permissions)
        .map_err(|e| format!("Failed to set file permissions: {e}"))?;
    staged
        .file
        .sync_all()
        .map_err(|e| format!("Failed to sync project edit: {e}"))?;

    check_parent(&req.project, parent, &parent_dir)?;
    if let Some(file) = &previous {
        let current = open_file(&parent_dir, name)?.ok_or(CHANGED)?;
        if !same_file(file, &current)? || sha256_hex(&read_file(&current, name)?) != req.revision {
            return Err(CHANGED.into());
        }
    }
    authorize()?;
    staged.publish(name, previous.is_some())?;

    check_parent(&req.project, parent, &parent_dir)?;
    let replaced = open_file(&parent_dir, name)?.ok_or("Could not confirm project edit; reload")?;
    let after = sha256_hex(&read_file(&replaced, name)?);
    if !same_file(&staged.file, &replaced)? || after != sha256_hex(req.content.as_bytes()) {
        return Err("Could not confirm project edit; reload".into());
    }

    Ok(ProjectSaveResult {
        host_id: req.host_id.clone(),
        project: req.project.clone(),
        path: req.path.clone(),
        revision: after,
    })
}
