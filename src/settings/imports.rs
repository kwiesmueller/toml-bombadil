use crate::settings::packages::Package;
use crate::settings::profiles::ActiveProfile;
use crate::settings::Settings;
use crate::Profile;
use anyhow::anyhow;
use colored::Colorize;
use config::{Config, File};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::{debug, warn};

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum ImportPath {
    /// Plain string path (v4 format): `import = ["path/to/file.toml"]`
    Simple(PathBuf),
    /// Struct with path field (v3 format): `import = [{path = "path/to/file.toml"}]`
    Struct { path: PathBuf },
}

impl ImportPath {
    pub fn path(&self) -> &PathBuf {
        match self {
            ImportPath::Simple(p) => p,
            ImportPath::Struct { path } => path,
        }
    }
}

/// An imported configuration, same as `Settings` but without `dotfiles_dir`
#[derive(Debug, Deserialize, Serialize)]
pub struct ImportedSettings {
    #[serde(default)]
    pub source_paths_are_relative: bool,

    #[serde(skip)]
    pub source_path: PathBuf,

    #[serde(default)]
    pub settings: ActiveProfile,

    #[serde(default)]
    pub profiles: HashMap<String, Profile>,

    /// Paths to merge with the main configuration
    #[serde(default)]
    pub import: Vec<ImportPath>,

    /// Package lists written at the top level (`[packages.NAME]`), the layout
    /// used by standalone package files such as `packages/cli.toml`.
    #[serde(default)]
    pub packages: HashMap<String, Package>,
}

impl Settings {
    pub(crate) fn merge_imports(&mut self) -> anyhow::Result<()> {
        let mut absolute_paths: HashMap<PathBuf, bool> = HashMap::new();
        let import_paths: Vec<PathBuf> = self
            .import
            .iter()
            .map(|import| import.path().clone())
            .map(|path| {
                if path.is_absolute() {
                    absolute_paths.insert(path.to_owned(), true);
                    path
                } else {
                    self.get_dotfiles_path().unwrap().join(path)
                }
            })
            .collect();

        for path in import_paths.iter() {
            if path.exists() {
                let sub_setting: Result<ImportedSettings, anyhow::Error> = Config::builder()
                    .add_source(File::from(path.as_path()))
                    .build()?
                    .try_deserialize()
                    .map_err(|err| anyhow!("{} : {}", "Config format error".red(), err));

                match sub_setting {
                    Ok(mut sub_settings) => {
                        if absolute_paths.contains_key(path)
                            && sub_settings.source_paths_are_relative
                        {
                            eprintln!(
                                "{} Cannot import file \"{}\" as relative when specified as an absolute in the parent config",
                                "Error".red(),
                                path.display(),
                            );
                            continue;
                        }
                        if sub_settings.source_paths_are_relative {
                            sub_settings.source_path = path
                                .strip_prefix(self.get_dotfiles_path().unwrap())
                                .unwrap()
                                .to_owned();
                        }
                        if sub_settings.settings.run_hooks_in_dotfiles_dir {
                            return Err(anyhow!(
                                "Cannot import file \"{}\" with run_hooks_in_dotfiles_dir set to true, must be set in root config",
                                path.display()
                            ));
                        }
                        self.merge(sub_settings)
                    }
                    Err(err) => {
                        eprintln!("Error loading settings from : {:?} {}", path, err)
                    }
                }
            } else {
                eprintln!(
                    "{} {}",
                    "Unable to find bombadil import file".red(),
                    path.display()
                );
            }
        }

        Ok(())
    }

    fn merge(&mut self, sub_settings: ImportedSettings) {
        self.settings
            .prehooks
            .extend_from_slice(&sub_settings.settings.prehooks);
        self.settings
            .posthooks
            .extend_from_slice(&sub_settings.settings.posthooks);
        self.settings
            .vars
            .extend_from_slice(&sub_settings.settings.vars);
        self.import.extend_from_slice(&sub_settings.import);
        for (key, value) in sub_settings.settings.dots.iter() {
            let mut key = key.clone();
            let mut dot_with_sub_path = value.clone();
            if sub_settings.source_paths_are_relative {
                let parent_path = sub_settings.source_path.parent().unwrap();
                key = parent_path.join(key).to_str().unwrap().to_owned();
                dot_with_sub_path.source = parent_path.join(&value.source);
                debug!(
                    original = %value.source.display(),
                    resolved = ?dot_with_sub_path.source,
                    "Resolving relative source path"
                );
            }
            if self.settings.dots.contains_key(&key) {
                warn!(key = %key, "Duplicate key in imports, skipping");
                continue;
            }
            if let Some(hard_copy_target) = &dot_with_sub_path.hard_copy_target {
                debug!(target = ?hard_copy_target, "Hard copy target configured");
            }
            self.settings.dots.insert(key.to_owned(), dot_with_sub_path);
        }
        // Packages may sit under `[settings.packages]` or at the top level.
        for (key, package) in sub_settings
            .settings
            .packages
            .into_iter()
            .chain(sub_settings.packages)
        {
            if self.settings.packages.contains_key(&key) {
                warn!(key = %key, "Duplicate package in imports, skipping");
                continue;
            }
            self.settings.packages.insert(key, package);
        }
        self.profiles.extend(sub_settings.profiles);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn merge_imports_reads_packages_from_imported_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packages")).unwrap();
        // Top-level layout, as in a standalone package list.
        fs::write(
            dir.path().join("packages/cli.toml"),
            "[packages.ripgrep]\ntags = [\"cli\"]\n[packages.ripgrep.install]\ndnf = \"ripgrep\"\n",
        )
        .unwrap();
        // `[settings.packages]` layout, next to dots.
        fs::write(
            dir.path().join("tools.toml"),
            "[settings.packages.jq]\ntags = [\"cli\"]\n[settings.packages.jq.install]\napt = \"jq\"\n",
        )
        .unwrap();

        let mut settings = Settings {
            dotfiles_dir: dir.path().to_path_buf(),
            import: vec![
                ImportPath::Simple("packages/cli.toml".into()),
                ImportPath::Simple("tools.toml".into()),
            ],
            ..Default::default()
        };
        settings.merge_imports().unwrap();

        let mut names: Vec<&String> = settings.settings.packages.keys().collect();
        names.sort();
        assert_eq!(names, vec!["jq", "ripgrep"]);
        assert_eq!(
            settings.settings.packages["ripgrep"].tags,
            vec!["cli".to_string()]
        );
    }
}
