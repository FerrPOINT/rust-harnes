//! Read the files emitted by Fleet Control for one generation.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use dsh_llm::chat_completions::API_KEY_ENV;
use dsh_protocol::fleet::FleetDeploymentDescriptor;
use dsh_sdk_server::server::fleet::{
    FLEET_HUB_PROVIDER, FleetPromptConfig, HubCallbackConfig, WorkspaceCommandConfig,
};
use dsh_session::profile_sessions_dir;
use serde::Deserialize;

use crate::config::{
    CliConfig, DirectFleetModel, FleetSection, ProviderSection, ResolvedConfig, SessionSection,
    resolve,
};
use crate::error::CliError;

const WORKSPACE: &str = "/workspace";
const PATCH: &str = "/etc/dsh/agent.patch.yml";
const TOKEN_FILE: &str = "/etc/dsh/fleet.token";
const CALLBACK_FILE: &str = "/etc/dsh/hub-callback.json";
const SKILLS: &str = "/pdlc-kit/skills";
const DATA: &str = "/data";
const HUB_MODEL_ENDPOINT: &str = "https://fleet-managed-model.invalid/v1";

#[derive(Deserialize)]
#[serde(tag = "id", deny_unknown_fields)]
enum InstalledPatch {
    #[serde(rename = "llm-pi-ai")]
    Provider { config: ProviderPatch },
    #[serde(rename = "system-prompt")]
    Persona { config: PersonaPatch },
    #[serde(rename = "skill-filesystem")]
    Skills { config: SkillsPatch },
    #[serde(rename = "lsp-stdio")]
    Lsp { config: dsh_remote::lsp::LspConfig },
    #[serde(rename = "persistent-bash")]
    PersistentBash {
        config: dsh_shell::persistent::PersistentShellConfig,
    },
    #[serde(rename = "persistent-pwsh")]
    PersistentPwsh {
        config: dsh_shell::persistent::PersistentShellConfig,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderPatch {
    providers: BTreeMap<String, PublishedProvider>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PublishedProvider {
    display_name: String,
    api: String,
    #[serde(rename = "baseURL")]
    base_url: String,
    models: Vec<PublishedModel>,
    api_key_env: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedModel {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersonaPatch {
    persona_prefix: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SkillsPatch {
    include_default_roots: bool,
    custom_skill_dirs: Vec<PathBuf>,
    watch: bool,
}

struct InstalledConfig {
    cli: CliConfig,
    prompt: FleetPromptConfig,
    direct_model: Option<DirectFleetModel>,
}

pub fn load(path: &Path) -> Result<(ResolvedConfig, FleetPromptConfig), CliError> {
    let descriptor: FleetDeploymentDescriptor = read(path)?;
    validate_paths(&descriptor).map_err(|detail| invalid(path, detail))?;
    let patch = read(&descriptor.patches[0])?;
    let InstalledConfig {
        mut cli,
        prompt,
        direct_model,
    } = config(descriptor, patch).map_err(|detail| invalid(path, detail))?;
    let data = Path::new(DATA);
    for directory in [prompt.skills_dir.as_path(), data] {
        if !directory.is_dir() {
            return Err(invalid(
                path,
                &format!(
                    "Fleet deployment mount is unavailable: {}",
                    directory.display()
                ),
            ));
        }
    }
    cli.session.sessions_dir =
        Some(profile_sessions_dir(data).map_err(|error| invalid(path, &error.to_string()))?);
    Ok((
        resolve(&cli, &path.display().to_string(), true, direct_model)?,
        prompt,
    ))
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, CliError> {
    let raw = std::fs::read(path).map_err(|source| CliError::ConfigIo {
        path: path.to_owned(),
        source,
    })?;
    serde_json::from_slice(&raw).map_err(|error| invalid(path, &error.to_string()))
}

fn invalid(path: &Path, detail: &str) -> CliError {
    CliError::config_invalid(path.display().to_string(), detail.to_owned())
}

fn validate_paths(descriptor: &FleetDeploymentDescriptor) -> Result<(), &'static str> {
    if descriptor.cwd != Path::new(WORKSPACE)
        || descriptor.token_file != Path::new(TOKEN_FILE)
        || descriptor.patches != [PathBuf::from(PATCH)]
        || descriptor.port < 1024
    {
        return Err("Invalid installed Fleet descriptor paths or port");
    }
    Ok(())
}

fn config(
    descriptor: FleetDeploymentDescriptor,
    patches: Vec<InstalledPatch>,
) -> Result<InstalledConfig, &'static str> {
    let mut providers = None;
    let mut persona = None;
    let mut skills = None;
    let mut lsp = None;
    let mut persistent_bash = None;
    let mut persistent_pwsh = None;
    for patch in patches {
        let duplicate = match patch {
            InstalledPatch::Provider { config } => providers.replace(config.providers).is_some(),
            InstalledPatch::Persona { config } => persona.replace(config.persona_prefix).is_some(),
            InstalledPatch::Skills { config } => skills.replace(config).is_some(),
            InstalledPatch::Lsp { config } => lsp.replace(config).is_some(),
            InstalledPatch::PersistentBash { config } => persistent_bash.replace(config).is_some(),
            InstalledPatch::PersistentPwsh { config } => persistent_pwsh.replace(config).is_some(),
        };
        if duplicate {
            return Err("Fleet installed more than one patch of the same kind");
        }
    }
    if persistent_bash.is_some() && persistent_pwsh.is_some() {
        return Err("Fleet must select only one persistent shell");
    }
    let providers = providers
        .filter(|providers| providers.len() == 1)
        .ok_or("Fleet must publish one installed provider")?;
    let provider = providers
        .get(&descriptor.provider)
        .ok_or("Fleet provider patch differs from its descriptor")?;
    if provider.api != "openai-completions"
        || provider.display_name != descriptor.provider
        || !matches!(provider.models.as_slice(), [model] if model.id == descriptor.model && model.name == descriptor.model)
    {
        return Err("Fleet provider patch differs from its descriptor");
    }
    let (hub_callback, direct_model) = match descriptor.hub_callback_origin {
        Some(origin)
            if descriptor.provider == FLEET_HUB_PROVIDER
                && provider.base_url == HUB_MODEL_ENDPOINT
                && provider.api_key_env.is_none() =>
        {
            (
                Some(HubCallbackConfig {
                    origin,
                    credential_file: PathBuf::from(CALLBACK_FILE),
                }),
                None,
            )
        }
        None if descriptor.provider != FLEET_HUB_PROVIDER
            && provider.api_key_env.as_deref() == Some(API_KEY_ENV) =>
        {
            (
                None,
                Some(DirectFleetModel {
                    provider: descriptor.provider,
                    base_url: provider.base_url.clone(),
                }),
            )
        }
        _ => return Err("Fleet published inconsistent model transport settings"),
    };
    let skills = skills.ok_or("Fleet must publish its installed skill root")?;
    if skills.include_default_roots
        || skills.watch
        || skills.custom_skill_dirs != [PathBuf::from(SKILLS)]
    {
        return Err("Invalid installed Fleet skill root");
    }
    let workspace_command = match (
        descriptor.workspace_command_sha256,
        descriptor.workspace_git_env,
    ) {
        (None, None) => None,
        (Some(sha256), Some(git_environment)) => Some(WorkspaceCommandConfig {
            sha256,
            git_environment,
        }),
        _ => return Err("Fleet workspace policy requires a digest and its Git environment"),
    };
    let fleet = FleetSection {
        listen: SocketAddr::from((Ipv4Addr::UNSPECIFIED, descriptor.port)),
        deployment_id: descriptor.deployment_id,
        revision: descriptor.revision,
        token_file: descriptor.token_file,
        workflow_env_keys: descriptor.workflow_env_keys,
        workspace_command,
        research_policy_sha256: descriptor.research_policy_sha256,
        hub_callback,
    };
    let prompt = FleetPromptConfig {
        persona,
        skills_dir: PathBuf::from(SKILLS),
    };
    Ok(InstalledConfig {
        cli: CliConfig {
            provider: ProviderSection {
                model: Some(descriptor.model),
                ..ProviderSection::default()
            },
            session: SessionSection {
                working_directory: Some(descriptor.cwd),
                ..SessionSection::default()
            },
            fleet: Some(fleet),
            lsp,
            persistent_bash,
            persistent_pwsh,
            ..CliConfig::default()
        },
        prompt,
        direct_model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn descriptor() -> FleetDeploymentDescriptor {
        serde_json::from_value(json!({
            "deploymentId":"8ce88a09-7515-41fa-9c73-c80976e8843d","revision":"a".repeat(64),
            "model":"fixture","provider":"fleet-hub","cwd":WORKSPACE,"port":18433,
            "patches":[PATCH],"tokenFile":TOKEN_FILE,"hubCallbackOrigin":"http://fleet.example.test"
        }))
        .unwrap()
    }

    fn patches() -> Value {
        json!([
            {"id":"llm-pi-ai","config":{"providers":{"fleet-hub":{
                "displayName":"fleet-hub","api":"openai-completions",
                "baseURL":HUB_MODEL_ENDPOINT,"models":[{"id":"fixture","name":"fixture"}]
            }}}},
            {"id":"system-prompt","config":{"personaPrefix":"Fixture assigned persona"}},
            {"id":"skill-filesystem","config":{"includeDefaultRoots":false,"customSkillDirs":[SKILLS],"watch":false}}
        ])
    }

    #[test]
    fn loads_the_installed_model_persona_and_skill_root() {
        let desc = descriptor();
        validate_paths(&desc).unwrap();
        let installed = config(desc, serde_json::from_value(patches()).unwrap()).unwrap();
        assert!(installed.direct_model.is_none());
        assert_eq!(installed.cli.provider.model.as_deref(), Some("fixture"));
        let fleet = installed.cli.fleet.unwrap();
        assert_eq!(fleet.listen, "0.0.0.0:18433".parse().unwrap());
        assert_eq!(
            fleet.hub_callback.unwrap().credential_file,
            Path::new(CALLBACK_FILE)
        );
        assert_eq!(
            installed.prompt.persona.as_deref(),
            Some("Fixture assigned persona")
        );
        assert_eq!(installed.prompt.skills_dir, Path::new(SKILLS));
    }

    #[test]
    fn reads_lsp_from_the_installed_profile_patch() {
        let mut patches = patches();
        patches.as_array_mut().unwrap().push(json!({
            "id":"lsp-stdio",
            "config":{"servers":{"rust":{"command":"rust-analyzer","extensionToLanguage":{".rs":"rust"}}}}
        }));
        let installed = config(descriptor(), serde_json::from_value(patches).unwrap()).unwrap();
        let settings = installed.cli.lsp.unwrap();
        assert_eq!(settings.servers["rust"].command, Path::new("rust-analyzer"));
        assert_eq!(
            settings.servers["rust"].extension_to_language[".rs"],
            "rust"
        );
    }

    #[test]
    fn reads_persistent_bash_from_the_installed_profile_patch() {
        let mut patches = patches();
        patches.as_array_mut().unwrap().push(json!({
            "id":"persistent-bash","config":{"backendType":"shell","timeoutMs":15000,"maxOutputChars":4000}
        }));
        let installed = config(descriptor(), serde_json::from_value(patches).unwrap()).unwrap();
        let settings = installed.cli.persistent_bash.unwrap();
        assert_eq!(settings.backend_type, "shell");
        assert_eq!(settings.timeout_ms, 15_000);
        assert_eq!(settings.max_output_chars, 4000);
    }

    #[test]
    fn selects_only_the_published_direct_provider_and_its_dedicated_key() {
        let direct_descriptor = || {
            let mut desc = descriptor();
            desc.provider = "direct-fixture".into();
            desc.hub_callback_origin = None;
            desc
        };
        let mut patch = patches();
        let mut provider = patch[0]["config"]["providers"]["fleet-hub"].take();
        provider["displayName"] = json!("direct-fixture");
        provider["baseURL"] = json!("https://example.test/v1");
        provider["apiKeyEnv"] = json!(API_KEY_ENV);
        patch[0]["config"]["providers"] = json!({"direct-fixture":provider});
        let installed = config(
            direct_descriptor(),
            serde_json::from_value(patch.clone()).unwrap(),
        )
        .unwrap();
        assert!(installed.cli.fleet.unwrap().hub_callback.is_none());
        assert_eq!(
            installed.direct_model.unwrap(),
            DirectFleetModel {
                provider: "direct-fixture".into(),
                base_url: "https://example.test/v1".into(),
            }
        );
        patch[0]["config"]["providers"]["direct-fixture"]["apiKeyEnv"] = json!("DEEPSEEK_API_KEY");
        assert!(config(direct_descriptor(), serde_json::from_value(patch).unwrap()).is_err());
    }

    #[test]
    fn rejects_conflicting_model_paths_and_partial_workspace_policy() {
        let mut desc = descriptor();
        desc.patches.push("/workspace/agent.patch.yml".into());
        assert!(validate_paths(&desc).is_err());
        let mut desc = descriptor();
        desc.workspace_command_sha256 = Some("a".repeat(64));
        assert!(
            config(desc, serde_json::from_value(patches()).unwrap())
                .err()
                .unwrap()
                .contains("Git environment")
        );
        let mut patches = patches();
        patches[0]["config"]["providers"]["fleet-hub"]["models"][0]["id"] = json!("foreign");
        assert!(
            config(descriptor(), serde_json::from_value(patches).unwrap())
                .err()
                .unwrap()
                .contains("differs")
        );
    }
}
