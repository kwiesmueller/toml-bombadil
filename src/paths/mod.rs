use crate::error::Error::{
    Backup, Copy, SetPermissions, SourceNotFound, Symlink, TargetNotFound, TemplateNotFound, Unlink,
};
use crate::error::*;
use crate::settings::dotfile_dir;
use crate::{Dot, DotVar};
use anyhow::anyhow;
use dirs::home_dir;
use std::io::{BufRead, BufReader};
use std::os::unix;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::{fs, io};
use tracing::{debug, info, warn};

pub trait DotPaths {
    /// Return the target path of a dot entry either absolute or relative to $HOME
    fn target(&self) -> Result<PathBuf>;

    /// Resolve dot source copy path ({dotfiles/dotsource) against user defined dotfile directory
    /// Check if file exists
    fn source(&self) -> Result<PathBuf>;

    /// Resolve the dotfile rendered template path
    fn copy_path(&self) -> Result<PathBuf>;

    /// Build the rendered template path, use this to create the rendered file
    fn build_copy_path(&self) -> PathBuf;

    /// Remove the dotfile target symlink
    fn unlink(&self) -> Result<()>;

    /// Symlink the dotfile to its destination
    fn symlink(&self) -> Result<()>;

    fn resolve_var_path(&self) -> Option<PathBuf>;

    fn hard_copy_target(&self) -> Option<Result<PathBuf>>;
}

impl DotPaths for Dot {
    fn target(&self) -> Result<PathBuf> {
        if self.target.is_absolute() {
            Ok(self.target.clone())
        } else {
            home_dir()
                .map(|home| home.join(&self.target))
                .ok_or_else(|| TargetNotFound(self.target.clone()))
        }
    }

    fn hard_copy_target(&self) -> Option<Result<PathBuf>> {
        self.hard_copy_target.as_ref()?;
        let hard_copy_target = self.hard_copy_target.clone().unwrap();
        if hard_copy_target.is_absolute() {
            Some(Ok(hard_copy_target.clone()))
        } else {
            Some(
                home_dir()
                    .map(|home| home.join(hard_copy_target.clone()))
                    .ok_or_else(|| TargetNotFound(hard_copy_target.clone())),
            )
        }
    }

    fn source(&self) -> Result<PathBuf> {
        let path = dotfile_dir().join(&self.source);

        if path.exists() {
            Ok(path)
        } else {
            Err(SourceNotFound(path))
        }
    }

    fn copy_path(&self) -> Result<PathBuf> {
        let path = self.build_copy_path();

        path.canonicalize()
            .map_err(|error| TemplateNotFound { path, error })
    }

    fn build_copy_path(&self) -> PathBuf {
        dotfile_dir().join(".dots").join(&self.source)
    }

    fn unlink(&self) -> Result<()> {
        unlink(&self.target)
    }

    fn symlink(&self) -> Result<()> {
        let copy_path = &self.copy_path()?;
        let target = &self.target()?;
        let hard_copy_target = match self.hard_copy_target() {
            Some(Ok(path)) => Some(path),
            Some(Err(cause)) => return Err(cause),
            None => None,
        };

        // A symlink left at the hard copy target (older versions copied the link
        // itself with `sudo cp -R`) is not a hard copy: replace it.
        let hard_copy_exists = match hard_copy_target.clone() {
            Some(path) if path.is_symlink() => {
                remove_file_maybe_sudo(&path)?;
                false
            }
            Some(path) => path.exists(),
            None => false,
        };
        let hard_copy_permissions_match = match self.hard_copy_permissions {
            None => true,
            Some(target_permissions) => {
                if let Some(hard_copy_target) = hard_copy_target.clone() {
                    if hard_copy_target.exists() {
                        let metadata = hard_copy_target.metadata().unwrap();
                        let permissions = metadata.permissions().mode();
                        permissions & 0o777 == target_permissions
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };

        if let Some(parent) = target.parent() {
            if !parent.exists() {
                debug!(parent = ?parent, "Creating parent directory");
                let create_fs_err = fs::create_dir_all(parent);
                match create_fs_err {
                    Ok(_) => Ok(()),
                    Err(cause) => match cause.kind() {
                        std::io::ErrorKind::PermissionDenied => symlink_as_sudo(self),
                        _ => Err(Symlink {
                            source_path: copy_path.to_owned(),
                            target: target.to_owned(),
                            cause,
                        }),
                    },
                }?;
            }
        }

        // Checked after creating the parent: `symlink_as_sudo` may have linked already.
        let symlink_exists = if let Ok(target) = target.canonicalize() {
            &target == copy_path
        } else {
            false
        };

        // Link
        if !symlink_exists {
            let symlink_err = unix::fs::symlink(copy_path, target);
            match symlink_err {
                Ok(_) => Ok(()),
                Err(cause) => match cause.kind() {
                    std::io::ErrorKind::AlreadyExists => {
                        move_original_to_backup(target)?;
                        self.symlink()
                    }
                    std::io::ErrorKind::PermissionDenied => symlink_as_sudo(self),
                    _ => Err(Symlink {
                        source_path: copy_path.to_owned(),
                        target: target.to_owned(),
                        cause,
                    }),
                },
            }?;
        }

        // Make hard copy if needed.
        if !hard_copy_exists {
            if let Some(hard_copy_target) = hard_copy_target.clone() {
                debug!(source = ?copy_path, dest = ?hard_copy_target, "Making hard copy");
                copy(copy_path, hard_copy_target.as_path())?;
            }
        }

        // Set hard copy permissions if needed.
        if !hard_copy_permissions_match {
            if let Some(hard_copy_target) = hard_copy_target.clone() {
                if let Some(hard_copy_permissions) = self.hard_copy_permissions {
                    debug!(path = ?hard_copy_target, permissions = format!("{:o}", hard_copy_permissions), "Setting hard copy permissions");
                    set_permissions(hard_copy_target.as_path(), hard_copy_permissions)?;
                }
            }
        }

        Ok(())
    }

    fn resolve_var_path(&self) -> Option<PathBuf> {
        self.resolve_from_source(&self.source, &self.vars)
    }
}

/// Backup a file and then unlink it (public interface for conflict resolution)
pub fn backup_and_unlink(target: &Path) -> Result<()> {
    if target.exists() && !target.is_symlink() {
        move_original_to_backup(target)?;
    } else if target.exists() {
        unlink(target)?;
    }
    Ok(())
}

fn move_original_to_backup(target: &Path) -> Result<()> {
    let target_as_non_absolute = if target.is_absolute() {
        target.strip_prefix("/").unwrap()
    } else {
        target
    };
    let backup_path = dotfile_dir().join(".backups").join(target_as_non_absolute);
    info!(target = ?target, backup = ?backup_path, "Backing up original file");

    if let Some(parent) = backup_path.parent() {
        if !parent.exists() {
            debug!(parent = ?parent, "Creating backup parent directory");
            fs::create_dir_all(parent).map_err(|cause| Backup {
                target: target.to_path_buf(),
                backup_path: backup_path.clone(),
                cause: anyhow!("Failed to create backup parent: {:?}", cause),
            })?;
        }
    }

    debug!(source = ?target, dest = ?backup_path, "Copying original file to backup");
    copy(target, &backup_path).map_err(|cause| Backup {
        target: target.to_path_buf(),
        backup_path,
        cause: cause.into(),
    })?;

    debug!(target = ?target, "Deleting original file");
    unlink(target)?;

    Ok(())
}

/// Copy a file or a directory (recursively), falling back to sudo where permissions require it.
///
/// Symlinks are resolved first, so the copy holds content, never a link.
fn copy(from: &Path, to: &Path) -> Result<()> {
    let from = &from.canonicalize().map_err(|cause| Copy {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        cause: anyhow!("Failed to resolve copy source: {:?}", cause),
    })?;

    if let Some(parent) = to.parent() {
        if !parent.exists() {
            debug!(parent = ?parent, "Creating copy target parent directory");
            match fs::create_dir_all(parent) {
                Ok(()) => (),
                Err(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => {
                    debug!(parent = ?parent, "Creating copy target parent directory with sudo");
                    let status = run_cmd(
                        format!("mkdir `{:?}`", parent),
                        Command::new("sudo").arg("mkdir").arg("-p").arg(parent),
                    )?;
                    if !status.success() {
                        return Err(Copy {
                            from: from.to_path_buf(),
                            to: to.to_path_buf(),
                            cause: anyhow!("Failed to create copy target parent (as sudo)"),
                        });
                    }
                }
                Err(cause) => {
                    return Err(Copy {
                        from: from.to_path_buf(),
                        to: to.to_path_buf(),
                        cause: anyhow!("Failed to create copy target parent: {:?}", cause),
                    })
                }
            }
        }
    }

    debug!(source = ?from, dest = ?to, "Copying");
    let copied = if from.is_dir() {
        copy_dir_all(from, to)
    } else {
        fs::copy(from, to).map(|_| ())
    };
    match copied {
        Ok(()) => (),
        Err(cause) => match cause.kind() {
            std::io::ErrorKind::PermissionDenied => {
                debug!(source = ?from, dest = ?to, "Copying file with sudo");
                let status = run_cmd(
                    format!("copy `{:?} -> {:?}`", from, to),
                    Command::new("sudo").arg("cp").arg("-R").arg(from).arg(to),
                )?;
                if !status.success() {
                    return Err(Copy {
                        from: from.to_path_buf(),
                        to: to.to_path_buf(),
                        cause: anyhow!("Failed to copy (as sudo)"),
                    });
                }
            }
            _ => {
                return Err(Copy {
                    from: from.to_path_buf(),
                    to: to.to_path_buf(),
                    cause: anyhow!("Failed to copy"),
                })
            }
        },
    };

    Ok(())
}

fn copy_dir_all(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir_all(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn remove_file_maybe_sudo(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => unlink_sudo(path),
        Err(error) => Err(Unlink {
            error,
            path: path.to_path_buf(),
        }),
    }
}

fn set_permissions(path: &Path, permissions: u32) -> Result<()> {
    debug!(path = ?path, permissions = format!("{:o}", permissions), "Setting permissions");

    let perm = fs::Permissions::from_mode(permissions);
    match fs::set_permissions(path, perm) {
        Ok(_) => (),
        Err(cause) => match cause.kind() {
            std::io::ErrorKind::PermissionDenied => {
                debug!(path = ?path, permissions = format!("{:o}", permissions), "Setting permissions with sudo");
                let status = run_cmd(
                    format!("chmod `{:o} {:?}`", permissions, path),
                    Command::new("sudo")
                        .arg("chmod")
                        .arg(format!("{:o}", permissions))
                        .arg(path),
                )?;
                if !status.success() {
                    return Err(SetPermissions {
                        path: path.to_path_buf(),
                        permissions,
                        cause: anyhow!("Failed to set permissions (as sudo)"),
                    });
                }
            }
            _ => {
                return Err(SetPermissions {
                    path: path.to_path_buf(),
                    permissions,
                    cause: cause.into(),
                });
            }
        },
    };

    Ok(())
}

fn symlink_as_sudo(dot: &Dot) -> Result<()> {
    let copy_path = &dot.copy_path()?;
    let target = &dot.target()?;

    if let Ok(target) = target.canonicalize() {
        if &target == copy_path {
            return Ok(());
        }
    }

    if let Some(parent) = target.parent() {
        debug!(parent = ?parent, "Creating parent directory with sudo");
        let status = run_cmd(
            format!("mkdir `{:?}`", parent),
            Command::new("sudo").arg("mkdir").arg("-p").arg(parent),
        )?;

        if !status.success() {
            return Err(Symlink {
                source_path: copy_path.to_owned(),
                target: target.to_owned(),
                cause: std::io::Error::other("Failed to create parent (as sudo)"),
            });
        }
    }

    debug!(source = ?copy_path, target = ?target, "Creating symlink with sudo");
    let status = run_cmd(
        format!("link `{:?} -> {:?}`", copy_path, target),
        Command::new("sudo")
            .arg("ln")
            .arg("-s")
            .arg(copy_path)
            .arg(target),
    )?;

    if !status.success() {
        return Err(Symlink {
            source_path: copy_path.to_owned(),
            target: target.to_owned(),
            cause: std::io::Error::other("Failed to create symlink (as sudo)"),
        });
    }

    Ok(())
}

pub fn unlink<P: AsRef<Path> + ?Sized>(path: &P) -> Result<()> {
    let unlink_err = unlink_safe(path);
    match unlink_err {
        Ok(_) => Ok(()),
        Err(cause) => match cause.kind() {
            std::io::ErrorKind::PermissionDenied => Err(Unlink {
                error: cause,
                path: path.as_ref().to_owned(),
            }),
            _ => unlink_sudo(path),
        },
    }
}

fn unlink_safe<P: AsRef<Path> + ?Sized>(path: &P) -> std::io::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        if path.as_ref().is_dir() {
            return fs::remove_dir_all(path);
        }
        return fs::remove_file(path);
    }

    Ok(())
}

fn unlink_sudo<P: AsRef<Path> + ?Sized>(path: &P) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }

    debug!(path = ?path.as_ref(), "Deleting symlink with sudo");
    let status = run_cmd(
        format!("unlink `{}`", path.as_ref().display()),
        Command::new("sudo").arg("rm").arg("-rf").arg(path.as_ref()),
    )?;
    if !status.success() {
        return Err(Unlink {
            error: std::io::Error::other("Failed to delete symlink (as sudo)"),
            path: path.as_ref().to_path_buf(),
        });
    }

    Ok(())
}

fn run_cmd(log_prefix: String, cmd: &mut Command) -> io::Result<ExitStatus> {
    let mut child = cmd.stderr(Stdio::piped()).stdout(Stdio::piped()).spawn()?;

    BufReader::new(child.stdout.take().unwrap())
        .lines()
        .for_each(|line| debug!(cmd = %log_prefix, "{}", line.unwrap_or_default()));

    BufReader::new(child.stderr.take().unwrap())
        .lines()
        .for_each(|line| warn!(cmd = %log_prefix, "{}", line.unwrap_or_default()));

    child.wait()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_copies_a_directory_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("theme");
        fs::create_dir_all(from.join("assets")).unwrap();
        fs::write(from.join("theme.conf"), "name = test").unwrap();
        fs::write(from.join("assets/bg.svg"), "<svg/>").unwrap();

        let to = dir.path().join("themes/01-test");
        copy(&from, &to).unwrap();

        assert_eq!(
            fs::read_to_string(to.join("theme.conf")).unwrap(),
            "name = test"
        );
        assert_eq!(
            fs::read_to_string(to.join("assets/bg.svg")).unwrap(),
            "<svg/>"
        );
    }

    /// A hard copy must hold the content, not a link back to the rendered dotfile:
    /// tools like SDDM ignore symlinks.
    #[test]
    fn copy_from_a_symlink_makes_a_real_file_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.desktop");
        fs::write(&file, "[Desktop Entry]").unwrap();
        let theme = dir.path().join("theme");
        fs::create_dir_all(&theme).unwrap();
        fs::write(theme.join("theme.conf"), "name = test").unwrap();

        let file_link = dir.path().join("session.desktop_linked");
        let theme_link = dir.path().join("theme_linked");
        unix::fs::symlink(&file, &file_link).unwrap();
        unix::fs::symlink(&theme, &theme_link).unwrap();

        let file_copy = dir.path().join("out/session.desktop");
        let theme_copy = dir.path().join("out/theme");
        copy(&file_link, &file_copy).unwrap();
        copy(&theme_link, &theme_copy).unwrap();

        assert!(!file_copy.is_symlink());
        assert_eq!(fs::read_to_string(&file_copy).unwrap(), "[Desktop Entry]");
        assert!(!theme_copy.is_symlink());
        assert!(theme_copy.is_dir());
        assert!(!theme_copy.join("theme.conf").is_symlink());
    }
}
