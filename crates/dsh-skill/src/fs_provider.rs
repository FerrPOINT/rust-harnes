//! Local filesystem skill provider (`FileSystemSkillProvider` of
//! `packages/skill/skill-filesystem/src/index.ts`): discovers directory-bundle
//! and flat Markdown skills from project, custom, and user roots, parses YAML
//! frontmatter, and loads bodies from the host filesystem.
//!
//! Not ported (see the crate README): the Chokidar/`watchFile` watcher
//! machinery and host-mutation invalidation, the `ctx.fs` filesystem-service
//! reads. Every lookup re-reads the roots,
//! so the catalog is always fresh — the role the TS watchers served.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use dsh_fs::{FsError, WorkspacePolicy};

use crate::error::{SkillError, SkillRegistryError};
use crate::frontmatter::{ParsedSkill, SkillFileIgnored, parse_skill_content};
use crate::provider::SkillProvider;
use crate::types::{
    BUNDLED_SKILL_RANK, CUSTOM_RANK, PROJECT_AGENTS_RANK, PROJECT_DSH_RANK, SOURCE_BUNDLED,
    SOURCE_CUSTOM, SOURCE_PROJECT_AGENTS, SOURCE_PROJECT_DSH, SOURCE_USER_AGENTS, SOURCE_USER_DSH,
    SkillCandidate, SkillDefinition, SkillLookupOptions, SkillProviderObservation,
    SkillResourceBase, SkillSummary, USER_AGENTS_RANK, USER_DSH_RANK,
};

/// Filesystem provider configuration (`Config`; the `watch*` fields are not
/// ported).
#[derive(Debug, Clone, Default)]
pub struct FileSystemSkillConfig {
    /// Unique provider name; defaults to `filesystem`.
    pub provider_name: Option<String>,
    /// Whether project and user roots are included around custom roots
    /// (default `true`).
    pub include_default_roots: Option<bool>,
    /// DeepSeek Harness config root; defaults to `$DSH_HOME` or `~/.dsh`.
    pub dsh_home: Option<PathBuf>,
    /// Shared agent config root; defaults to `$DSH_AGENTS_HOME` or
    /// `~/.agents`.
    pub agents_home: Option<PathBuf>,
    /// Additional skill roots scanned after project roots and before user
    /// roots.
    pub custom_skill_dirs: Vec<PathBuf>,
    /// Bundled skill root; defaults to `$DSH_BUNDLED_SKILL_DIR` when default
    /// roots are included, otherwise mounts none.
    pub bundled_skill_dir: Option<PathBuf>,
    /// Original project directory and its already-open workspace capability.
    pub project_workspace: Option<(PathBuf, Arc<WorkspacePolicy>)>,
}

/// One scanned root with its catalog provenance (`SkillRoot`; `environment`
/// and `trustedHost` are not ported — every root is host-local).
#[derive(Debug, Clone)]
struct SkillRoot {
    path: PathBuf,
    source: &'static str,
    rank: f64,
    skip_system: bool,
    project: Option<ProjectWorkspace>,
}

#[derive(Debug, Clone)]
struct ProjectWorkspace {
    origin: PathBuf,
    policy: Arc<WorkspacePolicy>,
    max_file_bytes: Option<u64>,
}

impl ProjectWorkspace {
    fn relative<'a>(&self, path: &'a Path) -> std::io::Result<&'a Path> {
        path.strip_prefix(&self.origin)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::PermissionDenied, error))
    }

    fn nearest_project(&self, cwd: &Path) -> PathBuf {
        cwd.ancestors()
            .take_while(|path| path.starts_with(&self.origin))
            .find(|path| {
                self.relative(path)
                    .is_ok_and(|rel| self.policy.directory().metadata(rel.join(".git")).is_ok())
            })
            .unwrap_or(cwd)
            .to_path_buf()
    }
}

/// One root entry of a skill root (`SkillRootEntry`).
struct SkillRootEntry {
    name: OsString,
    kind: EntryKind,
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
    Other,
}

/// The file behind one candidate (`LocalLocator`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LocalLocator {
    path: PathBuf,
    directory: PathBuf,
}

/// Provider that maps local project/user skill roots into the registry.
pub struct FileSystemSkillProvider {
    name: String,
    include_project_roots: bool,
    user_homes: Option<(PathBuf, PathBuf)>,
    custom_skill_dirs: Vec<PathBuf>,
    bundled_skill_dir: Option<PathBuf>,
    project: Option<ProjectWorkspace>,
}

impl FileSystemSkillProvider {
    /// Resolve the configuration; misconfiguration fails loud at
    /// construction.
    pub fn new(config: FileSystemSkillConfig) -> Result<Arc<Self>, SkillRegistryError> {
        let name = config
            .provider_name
            .unwrap_or_else(|| "filesystem".to_string());
        if name.is_empty() {
            return Err(SkillRegistryError::InvalidConfig(
                "skill-filesystem: providerName must be a non-empty string".to_string(),
            ));
        }
        let include_default_roots = config.include_default_roots.unwrap_or(true);
        let dsh_home = resolve_root(config.dsh_home.as_deref(), env_var("DSH_HOME"), || {
            home_dir().map(|home| home.join(".dsh"))
        })?;
        let agents_home = resolve_root(
            config.agents_home.as_deref(),
            env_var("DSH_AGENTS_HOME"),
            || home_dir().map(|home| home.join(".agents")),
        )?;
        let custom_skill_dirs = config
            .custom_skill_dirs
            .iter()
            .map(|root| absolutize(root))
            .collect();
        let bundled_skill_dir = config
            .bundled_skill_dir
            .or_else(|| {
                if include_default_roots {
                    env_var("DSH_BUNDLED_SKILL_DIR").map(PathBuf::from)
                } else {
                    None
                }
            })
            .map(|path| absolutize(&path));
        Ok(Arc::new(Self {
            name,
            include_project_roots: include_default_roots,
            user_homes: include_default_roots.then_some((dsh_home, agents_home)),
            custom_skill_dirs,
            bundled_skill_dir,
            project: config
                .project_workspace
                .map(|(origin, policy)| ProjectWorkspace {
                    origin,
                    policy,
                    max_file_bytes: None,
                }),
        }))
    }

    /// Discover only project roots through an already-open workspace.
    pub fn for_project(name: &str, policy: Arc<WorkspacePolicy>, max_file_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            include_project_roots: true,
            user_homes: None,
            custom_skill_dirs: Vec::new(),
            bundled_skill_dir: None,
            project: Some(ProjectWorkspace {
                origin: policy.canonical_root().to_owned(),
                policy,
                max_file_bytes: Some(max_file_bytes),
            }),
        })
    }

    /// The resolved provider name.
    pub fn provider_name(&self) -> &str {
        &self.name
    }

    /// The roots for one lookup, in rank order (`roots`).
    fn roots(&self, project: Option<ProjectWorkspace>, cwd: Option<&Path>) -> Vec<SkillRoot> {
        let mut roots = Vec::new();
        if self.include_project_roots
            && let Some(cwd) = cwd
            && let Some(project) = project
        {
            let project_root = project.nearest_project(cwd);
            roots.push(SkillRoot {
                path: project_root.join(".dsh").join("skills"),
                source: SOURCE_PROJECT_DSH,
                rank: PROJECT_DSH_RANK,
                skip_system: false,
                project: Some(project.clone()),
            });
            roots.push(SkillRoot {
                path: project_root.join(".agents").join("skills"),
                source: SOURCE_PROJECT_AGENTS,
                rank: PROJECT_AGENTS_RANK,
                skip_system: false,
                project: Some(project),
            });
        }
        for custom in &self.custom_skill_dirs {
            roots.push(SkillRoot {
                path: custom.clone(),
                source: SOURCE_CUSTOM,
                rank: CUSTOM_RANK,
                skip_system: false,
                project: None,
            });
        }
        if let Some((dsh_home, agents_home)) = &self.user_homes {
            roots.push(SkillRoot {
                path: dsh_home.join("skills"),
                source: SOURCE_USER_DSH,
                rank: USER_DSH_RANK,
                skip_system: true,
                project: None,
            });
            roots.push(SkillRoot {
                path: agents_home.join("skills"),
                source: SOURCE_USER_AGENTS,
                rank: USER_AGENTS_RANK,
                skip_system: false,
                project: None,
            });
        }
        if let Some(bundled) = &self.bundled_skill_dir {
            roots.push(SkillRoot {
                path: bundled.clone(),
                source: SOURCE_BUNDLED,
                rank: BUNDLED_SKILL_RANK,
                skip_system: false,
                project: None,
            });
        }
        roots
    }

    fn project(&self, cwd: Option<&Path>) -> Result<Option<ProjectWorkspace>, SkillError> {
        let Some(cwd) = cwd.filter(|_| self.include_project_roots) else {
            return Ok(None);
        };
        if let Some(project) = &self.project {
            project
                .relative(cwd)
                .map_err(|error| read_failed(cwd, &error))?;
            return Ok(Some(project.clone()));
        }
        let origin = find_project_root(cwd);
        let policy = WorkspacePolicy::new(&origin)
            .map_err(|error| SkillError::read_failed(error.to_string()))?;
        Ok(Some(ProjectWorkspace {
            origin,
            policy: Arc::new(policy),
            max_file_bytes: None,
        }))
    }
}

#[async_trait]
impl SkillProvider for FileSystemSkillProvider {
    fn name(&self) -> &str {
        &self.name
    }

    /// Discover local skill candidates (`list`). Roots that fail to read are
    /// logged and omitted, and the observation is marked incomplete.
    async fn list(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<SkillProviderObservation, SkillError> {
        let cwd = options.cwd.as_deref();
        let roots = self.roots(self.project(cwd)?, cwd);
        let mut complete = true;
        let mut candidates = Vec::new();
        for root in &roots {
            match discover_root(root, &self.name).await {
                Ok(discovered) => candidates.extend(discovered),
                Err(error) => {
                    complete = false;
                    tracing::warn!(
                        "skill root \"{}\" skipped: {}. Other roots remain available; check \
                         this directory's permissions and symlinks. Discovery retries on the \
                         next lookup.",
                        root.path.display(),
                        error
                    );
                }
            }
        }
        Ok(SkillProviderObservation {
            candidates,
            complete,
        })
    }

    /// Load a complete local skill body from the candidate's file locator
    /// (`get`); `None` when the file disappeared.
    async fn get(
        &self,
        candidate: &SkillCandidate,
        options: &SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, SkillError> {
        let locator: LocalLocator =
            serde_json::from_value(candidate.locator.clone()).map_err(|error| {
                SkillError::invalid_definition(format!(
                    "skill candidate locator is malformed: {error}"
                ))
            })?;
        let project = match candidate.summary.source.as_str() {
            SOURCE_PROJECT_DSH | SOURCE_PROJECT_AGENTS => {
                Some(self.project(options.cwd.as_deref())?.ok_or_else(|| {
                    SkillError::invalid_definition("project skill requires a workspace")
                })?)
            }
            _ => None,
        };
        let Some((parsed, resolved_path)) =
            parse_skill_file(&locator.path, project.as_ref()).await?
        else {
            return Ok(None);
        };
        Ok(Some(SkillDefinition {
            summary: SkillSummary {
                path: Some(resolved_path.display().to_string()),
                name: parsed.name,
                description: parsed.description,
                when_to_use: parsed.when_to_use,
                invocation: parsed.invocation,
                source: candidate.summary.source.clone(),
                provider: self.name.clone(),
                resource_base: Some(SkillResourceBase::Directory {
                    path: locator.directory.display().to_string(),
                }),
            },
            content: parsed.content,
            metadata: parsed.metadata,
        }))
    }
}

/// Discover every readable skill of one root (`discoverRoot`).
async fn discover_root(
    root: &SkillRoot,
    provider: &str,
) -> Result<Vec<SkillCandidate>, SkillError> {
    let mut entries = if let Some(project) = &root.project {
        let path = root.path.clone();
        let project = project.clone();
        tokio::task::spawn_blocking(move || list_project_entries(&project, &path))
            .await
            .map_err(|error| SkillError::read_failed(error.to_string()))??
    } else {
        list_root_entries(&root.path).await?
    };
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let mut skills = Vec::new();
    for entry in entries {
        if root.skip_system && entry.name == OsStr::new(".system") {
            continue;
        }
        let locator = match entry.kind {
            EntryKind::Directory => LocalLocator {
                path: entry.path.join("SKILL.md"),
                directory: entry.path.clone(),
            },
            EntryKind::File if entry.name.to_string_lossy().ends_with(".md") => LocalLocator {
                path: entry.path.clone(),
                directory: root.path.clone(),
            },
            _ => continue,
        };
        let Some((parsed, resolved_path)) =
            parse_skill_file(&locator.path, root.project.as_ref()).await?
        else {
            continue;
        };
        skills.push(SkillCandidate {
            summary: SkillSummary {
                path: Some(resolved_path.display().to_string()),
                name: parsed.name,
                description: parsed.description,
                when_to_use: parsed.when_to_use,
                invocation: parsed.invocation,
                source: root.source.to_string(),
                provider: provider.to_string(),
                resource_base: Some(SkillResourceBase::Directory {
                    path: locator.directory.display().to_string(),
                }),
            },
            rank: root.rank,
            locator: serde_json::to_value(&locator).map_err(|error| {
                SkillError::invalid_definition(format!(
                    "skill locator failed to serialize: {error}"
                ))
            })?,
            metadata: parsed.metadata,
        });
    }
    Ok(skills)
}

fn list_project_entries(
    project: &ProjectWorkspace,
    root: &Path,
) -> Result<Vec<SkillRootEntry>, SkillError> {
    let relative = project
        .relative(root)
        .map_err(|error| read_failed(root, &error))?;
    let dir = project.policy.directory();
    let directory = match dir.read_dir(relative) {
        Ok(directory) => directory,
        Err(error) if is_absent_path_error(&error) => return Ok(Vec::new()),
        Err(error) => return Err(read_failed(root, &error)),
    };
    let mut entries = Vec::new();
    for entry in directory {
        let name = entry
            .map_err(|error| read_failed(root, &error))?
            .file_name();
        let path = root.join(&name);
        let kind = match dir.metadata(relative.join(&name)) {
            Ok(metadata) if metadata.is_dir() => EntryKind::Directory,
            Ok(metadata) if metadata.is_file() => EntryKind::File,
            Ok(_) => EntryKind::Other,
            Err(error) => {
                tracing::warn!("project skill entry {} ignored: {error}", path.display());
                EntryKind::Other
            }
        };
        entries.push(SkillRootEntry { name, kind, path });
    }
    Ok(entries)
}

/// List one root's entries (`listSkillRootEntriesFromNode`); absent roots
/// yield no entries, other failures propagate.
async fn list_root_entries(root: &Path) -> Result<Vec<SkillRootEntry>, SkillError> {
    let mut entries = Vec::new();
    let mut read_dir = match tokio::fs::read_dir(root).await {
        Ok(read_dir) => read_dir,
        Err(error) if is_absent_path_error(&error) => return Ok(entries),
        Err(error) => {
            return Err(SkillError::read_failed(format!(
                "failed to read skill root directory {}: {error}",
                root.display()
            )));
        }
    };
    loop {
        let entry = match read_dir.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                return Err(SkillError::read_failed(format!(
                    "failed to read skill root directory {}: {error}",
                    root.display()
                )));
            }
        };
        let path = entry.path();
        let kind = match entry.file_type().await {
            Ok(file_type) if file_type.is_dir() => EntryKind::Directory,
            Ok(file_type) if file_type.is_file() => EntryKind::File,
            Ok(file_type) if file_type.is_symlink() => match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_dir() => EntryKind::Directory,
                Ok(metadata) if metadata.is_file() => EntryKind::File,
                Ok(_) => EntryKind::Other,
                Err(error) => {
                    tracing::warn!(
                        "skill entry {} ignored: failed to follow symbolic link: {}",
                        path.display(),
                        error
                    );
                    EntryKind::Other
                }
            },
            Ok(_) => EntryKind::Other,
            Err(error) => {
                tracing::warn!(
                    "skill entry {} ignored: failed to inspect: {}",
                    path.display(),
                    error
                );
                EntryKind::Other
            }
        };
        entries.push(SkillRootEntry {
            name: entry.file_name(),
            kind,
            path,
        });
    }
    Ok(entries)
}

/// Read and parse one skill file (`parseSkillFile`); rejected files warn and
/// yield `None`, absent files yield `None`, other read failures propagate as
/// `SKILL_READ_FAILED`.
async fn parse_skill_file(
    path: &Path,
    project: Option<&ProjectWorkspace>,
) -> Result<Option<(ParsedSkill, PathBuf)>, SkillError> {
    let (resolved, result) = if let Some(project) = project {
        let project = project.clone();
        let path = path.to_path_buf();
        let loaded = tokio::task::spawn_blocking(move || read_project_skill(&project, &path))
            .await
            .map_err(|error| SkillError::read_failed(error.to_string()))??;
        let Some((resolved, bytes)) = loaded else {
            return Ok(None);
        };
        (resolved, Ok(bytes))
    } else {
        let resolved = match tokio::fs::canonicalize(path).await {
            Ok(resolved) => resolved,
            Err(error) if is_absent_path_error(&error) => return Ok(None),
            Err(error) => return Err(read_failed(path, &error)),
        };
        let result = tokio::fs::read(&resolved).await;
        (resolved, result)
    };
    let bytes = match result {
        Ok(bytes) => bytes,
        Err(error) if is_absent_path_error(&error) => return Ok(None),
        Err(error) => return Err(read_failed(path, &error)),
    };
    // Node's utf8 read replaces malformed sequences; lossy decoding matches.
    let raw = String::from_utf8_lossy(&bytes);
    match parse_skill_content(&raw) {
        Ok(parsed) => Ok(Some((parsed, resolved))),
        Err(SkillFileIgnored(reason)) => {
            tracing::warn!("skill file {} ignored: {}", path.display(), reason);
            Ok(None)
        }
    }
}

fn read_project_skill(
    project: &ProjectWorkspace,
    path: &Path,
) -> Result<Option<(PathBuf, Vec<u8>)>, SkillError> {
    let dir = project.policy.directory();
    let relative = project
        .relative(path)
        .map_err(|error| read_failed(path, &error))?;
    let resolved = match dir.canonicalize(relative) {
        Ok(resolved) => resolved,
        Err(error) if is_absent_path_error(&error) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::warn!("project skill file {} ignored: {error}", path.display());
            return Ok(None);
        }
        Err(error) => return Err(read_failed(path, &error)),
    };
    let target = project
        .policy
        .resolve(&resolved)
        .map_err(|error| SkillError::read_failed(error.to_string()))?;
    let mut file = match project.policy.open_regular(&target) {
        Ok(file) => file,
        Err(FsError::NotFound { .. } | FsError::NotRegularFile { .. }) => return Ok(None),
        Err(error @ (FsError::OutsideRoot { .. } | FsError::PermissionDenied { .. })) => {
            tracing::warn!("project skill file {} ignored: {error}", path.display());
            return Ok(None);
        }
        Err(error) => return Err(SkillError::read_failed(error.to_string())),
    };
    let mut bytes = Vec::new();
    if let Some(max_bytes) = project.max_file_bytes {
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| read_failed(path, &error))?;
        if bytes.len() as u64 > max_bytes {
            return Err(SkillError::read_failed(format!(
                "skill file {} exceeds the workspace transfer limit",
                path.display(),
            )));
        }
    } else {
        file.read_to_end(&mut bytes)
            .map_err(|error| read_failed(path, &error))?;
    }
    Ok(Some((project.origin.join(resolved), bytes)))
}

/// The `SKILL_READ_FAILED` wrapper for host filesystem failures
/// (`readSkillText`'s non-absence branch).
fn read_failed(path: &Path, error: &std::io::Error) -> SkillError {
    SkillError::read_failed(format!(
        "failed to read skill file {}: {error}",
        path.display()
    ))
}

fn is_absent_path_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Walk up from `cwd` to the directory holding `.git`; without one, the
/// project root is the cwd itself (`findProjectRoot`).
fn find_project_root(cwd: &Path) -> PathBuf {
    let mut current = cwd;
    loop {
        if current.join(".git").exists() {
            return current.to_path_buf();
        }
        let Some(parent) = current.parent() else {
            return cwd.to_path_buf();
        };
        current = parent;
    }
}

fn env_var(name: &str) -> Option<OsString> {
    let value = std::env::var_os(name)?;
    if value.to_string_lossy().trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

fn home_dir() -> Option<PathBuf> {
    env_var("HOME")
        .or_else(|| env_var("USERPROFILE"))
        .map(PathBuf::from)
}

/// Resolve one root from an explicit path, an environment override, and a
/// default (`resolveRoot` of `dsh-home-paths`): explicit path, then non-blank
/// env, then the fallback; a leading `~` expands to the user home; the result
/// is absolute.
fn resolve_root(
    configured: Option<&Path>,
    env: Option<OsString>,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, SkillRegistryError> {
    let selected = match (configured, env) {
        (Some(configured), _) => configured.to_path_buf(),
        (None, Some(env)) => PathBuf::from(env),
        (None, None) => fallback().ok_or_else(|| {
            SkillRegistryError::InvalidConfig(
                "cannot resolve the user home directory: set dshHome/agentsHome or \
                 DSH_HOME/DSH_AGENTS_HOME"
                    .to_string(),
            )
        })?,
    };
    let selected = expand_home(&selected)?;
    Ok(absolutize(&selected))
}

/// Expand a leading `~` to the user home (`expandHomePath`).
fn expand_home(path: &Path) -> Result<PathBuf, SkillRegistryError> {
    let text = path.to_string_lossy();
    if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        let home = home_dir().ok_or_else(|| {
            SkillRegistryError::InvalidConfig(format!(
                "cannot expand ~ in \"{text}\": no user home directory is available"
            ))
        })?;
        return Ok(home.join(path.iter().skip(1).collect::<PathBuf>()));
    }
    Ok(path.to_path_buf())
}

/// The Node `resolve` equivalent: relative paths anchor at the process cwd.
fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        HasInvocation, SkillInvocationPolicy, is_model_invocable, is_user_invocable,
    };
    use std::collections::HashMap;

    fn write_file(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, content).expect("write");
    }

    fn write_skill(root: &Path, name: &str, description: &str) {
        write_file(
            &root.join(name).join("SKILL.md"),
            &format!("---\nname: {name}\ndescription: {description}\n---\n\n{name} body.\n"),
        );
    }

    fn write_flat_skill(root: &Path, name: &str, description: &str) {
        write_file(
            &root.join(format!("{name}.md")),
            &format!("---\nname: {name}\ndescription: {description}\n---\n\n{name} body.\n"),
        );
    }

    struct Home {
        _temp: tempfile::TempDir,
        project: PathBuf,
        dsh_home: PathBuf,
        agents_home: PathBuf,
        custom: PathBuf,
        bundled: PathBuf,
    }

    fn setup() -> Home {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let project = base.join("project");
        std::fs::create_dir_all(project.join(".git")).expect(".git");
        let home = Home {
            project,
            dsh_home: base.join("home/.dsh"),
            agents_home: base.join("home/.agents"),
            custom: base.join("custom-skills"),
            bundled: base.join("bundled-skills"),
            _temp: temp,
        };
        for dir in [
            &home.project,
            &home.dsh_home,
            &home.agents_home,
            &home.custom,
            &home.bundled,
        ] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        home
    }

    fn provider(home: &Home) -> Arc<FileSystemSkillProvider> {
        FileSystemSkillProvider::new(FileSystemSkillConfig {
            provider_name: None,
            include_default_roots: None,
            dsh_home: Some(home.dsh_home.clone()),
            agents_home: Some(home.agents_home.clone()),
            custom_skill_dirs: vec![home.custom.clone()],
            bundled_skill_dir: Some(home.bundled.clone()),
            project_workspace: None,
        })
        .expect("provider")
    }

    fn options(home: &Home) -> SkillLookupOptions {
        SkillLookupOptions {
            cwd: Some(home.project.clone()),
        }
    }

    /// TS skill-filesystem.spec.ts: "discovers project, custom, user, and
    /// agents skill roots in priority order".
    #[tokio::test]
    async fn discovers_roots_in_priority_order() {
        let home = setup();
        write_skill(
            &home.project.join(".dsh/skills"),
            "project-dsh-skill",
            "project dsh",
        );
        write_skill(
            &home.project.join(".agents/skills"),
            "project-agents-skill",
            "project agents",
        );
        write_skill(&home.custom, "custom-skill", "custom");
        write_flat_skill(&home.dsh_home.join("skills"), "user-dsh-skill", "user dsh");
        write_flat_skill(
            &home.agents_home.join("skills"),
            "user-agents-skill",
            "user agents",
        );
        write_skill(&home.bundled, "bundled-skill", "bundled");

        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        assert!(observation.complete);
        let by_name: HashMap<String, &SkillCandidate> = observation
            .candidates
            .iter()
            .map(|candidate| (candidate.summary.name.clone(), candidate))
            .collect();
        assert_eq!(by_name.len(), 6);
        let cases = [
            ("project-dsh-skill", SOURCE_PROJECT_DSH, PROJECT_DSH_RANK),
            (
                "project-agents-skill",
                SOURCE_PROJECT_AGENTS,
                PROJECT_AGENTS_RANK,
            ),
            ("custom-skill", SOURCE_CUSTOM, CUSTOM_RANK),
            ("user-dsh-skill", SOURCE_USER_DSH, USER_DSH_RANK),
            ("user-agents-skill", SOURCE_USER_AGENTS, USER_AGENTS_RANK),
            ("bundled-skill", SOURCE_BUNDLED, BUNDLED_SKILL_RANK),
        ];
        for (name, source, rank) in cases {
            let candidate = by_name.get(name).expect(name);
            assert_eq!(candidate.summary.source, source, "{name}");
            assert_eq!(candidate.rank, rank, "{name}");
            assert_eq!(candidate.summary.provider, "filesystem", "{name}");
        }
    }

    #[tokio::test]
    async fn loads_definitions_with_directory_resource_bases() {
        let home = setup();
        write_skill(&home.project.join(".dsh/skills"), "demo", "A demo");
        write_flat_skill(&home.custom, "flat", "A flat");
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        let demo = observation
            .candidates
            .iter()
            .find(|candidate| candidate.summary.name == "demo")
            .expect("demo");
        let loaded = provider
            .get(demo, &options(&home))
            .await
            .expect("get")
            .expect("demo loads");
        assert_eq!(loaded.content, "demo body.");
        assert_eq!(
            loaded.summary.resource_base,
            Some(SkillResourceBase::Directory {
                path: home.project.join(".dsh/skills/demo").display().to_string(),
            })
        );
        let flat = observation
            .candidates
            .iter()
            .find(|candidate| candidate.summary.name == "flat")
            .expect("flat");
        let loaded = provider
            .get(flat, &options(&home))
            .await
            .expect("get")
            .expect("flat loads");
        assert_eq!(
            loaded.summary.resource_base,
            Some(SkillResourceBase::Directory {
                path: home.custom.display().to_string(),
            })
        );
        // A skill removed after discovery is gone, not an error.
        std::fs::remove_file(home.custom.join("flat.md")).expect("remove");
        assert!(
            provider
                .get(flat, &options(&home))
                .await
                .expect("get")
                .is_none()
        );
    }

    /// TS skill-filesystem.spec.ts: "reports an unreadable trusted-host skill
    /// file as SKILL_READ_FAILED".
    #[tokio::test]
    async fn unreadable_skill_file_is_skill_read_failed() {
        let home = setup();
        write_skill(&home.bundled, "bundled-only", "bundled skill");
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        let candidate = &observation.candidates[0];
        let file = home.bundled.join("bundled-only/SKILL.md");
        std::fs::remove_file(&file).expect("remove");
        std::fs::create_dir(&file).expect("mkdir");
        let error = provider
            .get(candidate, &options(&home))
            .await
            .expect_err("read failure");
        assert_eq!(error.code(), crate::error::SkillErrorCode::ReadFailed);
        assert!(
            error.message().starts_with("failed to read skill file "),
            "{}",
            error.message()
        );
    }

    /// TS skill-filesystem.spec.ts: "skips invalid YAML skill files without
    /// hiding valid siblings".
    #[tokio::test]
    async fn invalid_files_are_skipped_without_hiding_siblings() {
        let home = setup();
        let root = home.project.join(".dsh/skills");
        write_skill(&root, "good-skill", "Good skill");
        write_file(
            &root.join("bad-yaml.md"),
            "---\nname: bad-yaml\ndescription: [unclosed\n---\n\nBad body.\n",
        );
        write_file(&root.join("no-frontmatter.md"), "# No frontmatter\n");
        write_skill(&root, "Bad Name", "invalid name");
        write_file(
            &root.join("bad-invocation.md"),
            "---\nname: bad-invocation\ndescription: Bad\nuserInvocable: false\n---\n\nBad.\n",
        );
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        assert!(observation.complete);
        let names: Vec<&str> = observation
            .candidates
            .iter()
            .map(|candidate| candidate.summary.name.as_str())
            .collect();
        assert_eq!(names, ["good-skill"]);
    }

    #[tokio::test]
    async fn system_directory_is_skipped_only_in_user_dsh() {
        let home = setup();
        write_skill(
            &home.dsh_home.join("skills/.system"),
            "system-skill",
            "hidden",
        );
        write_file(
            &home.custom.join(".system/SKILL.md"),
            "---\nname: custom-system\ndescription: visible\n---\n\nBody.\n",
        );
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        let names: Vec<&str> = observation
            .candidates
            .iter()
            .map(|candidate| candidate.summary.name.as_str())
            .collect();
        assert_eq!(names, ["custom-system"]);
    }

    #[tokio::test]
    async fn missing_roots_yield_an_empty_complete_catalog() {
        let home = setup();
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        assert!(observation.complete);
        assert!(observation.candidates.is_empty());
    }

    #[tokio::test]
    async fn invocation_policy_is_read_from_frontmatter() {
        let home = setup();
        let root = home.project.join(".dsh/skills");
        write_file(
            &root.join("model-only.md"),
            "---\nname: model-only\ndescription: Model only\nuser-invocable: false\n---\n\nBody.\n",
        );
        write_file(
            &root.join("user-only.md"),
            "---\nname: user-only\ndescription: User only\ndisable-model-invocation: true\n---\n\nBody.\n",
        );
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        let by_name: HashMap<String, SkillInvocationPolicy> = observation
            .candidates
            .iter()
            .map(|candidate| (candidate.summary.name.clone(), candidate.invocation()))
            .collect();
        let model_only = by_name.get("model-only").expect("model-only");
        assert!(is_model_invocable(&MockInvocable(*model_only)));
        assert!(!is_user_invocable(&MockInvocable(*model_only)));
        let user_only = by_name.get("user-only").expect("user-only");
        assert!(!is_model_invocable(&MockInvocable(*user_only)));
        assert!(is_user_invocable(&MockInvocable(*user_only)));
    }

    struct MockInvocable(SkillInvocationPolicy);
    impl crate::types::HasInvocation for MockInvocable {
        fn invocation(&self) -> SkillInvocationPolicy {
            self.0
        }
    }

    #[test]
    fn project_root_walks_up_to_git_and_falls_back_to_cwd() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path().join("repo");
        std::fs::create_dir_all(project.join(".git")).expect(".git");
        let nested = project.join("a/b/c");
        std::fs::create_dir_all(&nested).expect("nested");
        assert_eq!(find_project_root(&nested), project);
        let plain = temp.path().join("plain/nested");
        std::fs::create_dir_all(&plain).expect("plain");
        assert_eq!(find_project_root(&plain), plain);
    }

    #[test]
    fn home_resolution_precedence() {
        let configured = resolve_root(
            Some(Path::new("/configured")),
            Some(OsString::from("/env")),
            || Some(PathBuf::from("/fallback")),
        )
        .expect("resolve");
        assert_eq!(configured, PathBuf::from("/configured"));
        let from_env = resolve_root(None, Some(OsString::from("/env")), || {
            Some(PathBuf::from("/fallback"))
        })
        .expect("resolve");
        assert_eq!(from_env, PathBuf::from("/env"));
        let from_fallback =
            resolve_root(None, None, || Some(PathBuf::from("/fallback"))).expect("resolve");
        assert_eq!(from_fallback, PathBuf::from("/fallback"));
        assert!(resolve_root(None, None, || None).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_skills_cannot_follow_links_outside_the_workspace() {
        let home = setup();
        let outside = home
            .project
            .parent()
            .expect("project parent")
            .join("outside");
        write_flat_skill(&outside, "outside-skill", "Outside project");
        let root = home.project.join(".agents/skills");
        write_flat_skill(&root, "inside-skill", "Inside project");
        std::fs::create_dir(root.join("nested")).expect("nested skill directory");
        std::os::unix::fs::symlink(
            outside.join("outside-skill.md"),
            root.join("nested/SKILL.md"),
        )
        .expect("external skill file link");
        std::fs::create_dir(home.project.join(".dsh")).expect("DSH config root");
        std::os::unix::fs::symlink(&outside, home.project.join(".dsh/skills"))
            .expect("external root link");
        let provider = provider(&home);
        let lookup = options(&home);
        let observation = provider.list(&lookup).await.expect("list");
        let names: Vec<_> = observation
            .candidates
            .iter()
            .map(|candidate| candidate.summary.name.as_str())
            .collect();
        assert_eq!(names, ["inside-skill"]);

        let candidate = &observation.candidates[0];
        let path = root.join("inside-skill.md");
        std::fs::rename(&path, root.join("old.md")).expect("move skill file");
        std::os::unix::fs::symlink(outside.join("outside-skill.md"), path)
            .expect("replace already-discovered skill with a link");
        assert!(
            provider
                .get(candidate, &lookup)
                .await
                .expect("get")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_skills_are_followed_and_broken_links_skipped() {
        let home = setup();
        let external = tempfile::tempdir().expect("external");
        write_skill(external.path(), "linked-dir", "Linked directory");
        write_flat_skill(external.path(), "linked-flat", "Linked flat");
        let root = home.custom.clone();
        std::os::unix::fs::symlink(external.path().join("linked-dir"), root.join("linked-dir"))
            .expect("symlink dir");
        std::os::unix::fs::symlink(
            external.path().join("linked-flat.md"),
            root.join("linked-flat.md"),
        )
        .expect("symlink file");
        std::os::unix::fs::symlink(external.path().join("missing"), root.join("broken-link"))
            .expect("broken symlink");
        let provider = provider(&home);
        let observation = provider.list(&options(&home)).await.expect("list");
        let mut names: Vec<&str> = observation
            .candidates
            .iter()
            .map(|candidate| candidate.summary.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["linked-dir", "linked-flat"]);
        let flat = observation
            .candidates
            .iter()
            .find(|candidate| candidate.summary.name == "linked-flat")
            .expect("linked-flat");
        let loaded = provider
            .get(flat, &options(&home))
            .await
            .expect("get")
            .expect("loads");
        assert_eq!(loaded.content, "linked-flat body.");
        // The summary path is the resolved target, the resource base the
        // linked root.
        assert_eq!(
            loaded.summary.path.as_deref(),
            Some(
                external
                    .path()
                    .join("linked-flat.md")
                    .canonicalize()
                    .expect("canonical")
                    .to_str()
                    .expect("utf8")
            )
        );
        assert_eq!(
            loaded.summary.resource_base,
            Some(SkillResourceBase::Directory {
                path: home.custom.display().to_string(),
            })
        );
    }
}
