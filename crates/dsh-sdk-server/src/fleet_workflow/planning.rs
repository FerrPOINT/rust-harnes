//! Read-only repository and Wiki tools for the current planning assignment.

use dsh_tools::{CancelToken, ToolFailure};
use serde_json::{Map, Value, json};

use super::forge::{array, field, git_commit, symbolic_key};
use super::{CliReply, WorkflowAssignment, json_object, uuid_text};

const SOURCE_ACTIONS: &[&str] = &["context", "tree", "blob"];
const WIKI_LINK_PAGE: u32 = 50;

pub(super) fn forge_schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        ("required".to_owned(), json!(["action"])),
        (
            "properties".to_owned(),
            json!({
                "action": {"type":"string","enum":SOURCE_ACTIONS},
                "commit": {"type":"string","description":"Exact base commit returned by context."},
                "path": {"type":"string","description":"Relative repository path, required for blob and optional for tree."},
                "offset": {"type":"integer","description":"Zero-based tree item offset."}
            }),
        ),
    ])
}

pub(super) fn wiki_schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        (
            "properties".to_owned(),
            json!({
                "query": {"type":"string","description":"Omit to list linked spaces, or use a short search query."},
                "space": {"type":"string","description":"Exact space key from the linked space list."},
                "offset": {"type":"integer","description":"Zero-based search result offset."}
            }),
        ),
    ])
}

impl WorkflowAssignment {
    pub(super) async fn forge_source(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        let action = field(
            &args["action"],
            |action| SOURCE_ACTIONS.contains(&action),
            "Choose a Forge source action",
        )?;
        if let Some(reply) = self.planning_refusal(cancel).await? {
            return Ok(reply);
        }
        let source = self.tracker_source(cancel).await?;
        if source.exit_code != 0 {
            return Ok(source);
        }
        let source: Value = json_object(&source.output)?.into();
        let binding = &source["binding"];
        let owner = &self.scope.tracker;
        let invalid = "Tracker returned no verified repository for this assignment";
        if binding["task_id"] != owner.task_id
            || binding["root_task_id"] != owner.task_id
            || binding["project_id"] != owner.project_id
            || binding["tracker_instance_id"] != owner.tracker_instance_id
        {
            return Err(ToolFailure::new(invalid));
        }
        let repository = field(&binding["repository_id"], uuid_text, invalid)?;
        let namespace = field(&binding["namespace"]["namespace_id"], uuid_text, invalid)?;
        let registry = field(
            &binding["namespace"]["registry_instance_id"],
            uuid_text,
            invalid,
        )?;
        let base_ref = field(
            &binding["base_ref"],
            |reference| !reference.chars().any(char::is_control),
            invalid,
        )?;
        let branch = base_ref
            .strip_prefix("refs/heads/")
            .filter(|branch| !branch.is_empty())
            .ok_or_else(|| ToolFailure::new(invalid))?;
        let reply = self
            .forge_cli(&["repository", "get", "--id", repository], None, cancel)
            .await?;
        if reply.exit_code != 0 {
            return Ok(reply);
        }
        let repo: Value = json_object(&reply.output)?.into();
        let invalid = "Forge repository differs from the Tracker source binding";
        if repo["id"] != repository
            || repo["namespace"]["namespace_id"] != namespace
            || repo["namespace"]["registry_instance_id"] != registry
        {
            return Err(ToolFailure::new(invalid));
        }
        let name = field(&repo["public_name"], repository_name, invalid)?;
        let head = self
            .forge_cli(
                &[
                    "repository",
                    "commits",
                    "--repo",
                    name,
                    "--branch",
                    branch,
                    "--limit",
                    "1",
                ],
                None,
                cancel,
            )
            .await?;
        if head.exit_code != 0 {
            return Ok(head);
        }
        let head: Value = json_object(&head.output)?.into();
        let commit = field(
            &head["items"][0]["sha"],
            git_commit,
            "Forge base branch has no readable commit",
        )?;
        if action == "context" {
            return Ok(CliReply::json(json!({
                "repository_id":repository,"repository":name,"ref":base_ref,"commit":commit
            })));
        }
        if args["commit"] != commit {
            return Err(ToolFailure::new(
                "Forge base branch changed or the exact commit was omitted; read context",
            ));
        }
        let path = source_path(args, action == "blob")?;
        let mut command = vec!["repository", action, "--repo", name, "--git-ref", commit];
        if !path.is_empty() {
            command.extend(["--path", path]);
        }
        let offset;
        if action == "tree" {
            offset = page_offset(args)?.to_string();
            command.extend(["--limit", "20", "--offset", &offset]);
        }
        self.forge_cli(&command, None, cancel).await
    }

    pub(super) async fn wiki_project(
        &self,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<CliReply, ToolFailure> {
        if let Some(reply) = self.planning_refusal(cancel).await? {
            return Ok(reply);
        }
        let invalid = "Search requires a query and a linked Wiki space";
        let search = args
            .get("query")
            .map(|input| -> Result<_, ToolFailure> {
                let query = field(
                    input,
                    |query| {
                        !query.trim().is_empty()
                            && query.encode_utf16().count() <= 200
                            && !query.chars().any(char::is_control)
                    },
                    invalid,
                )?;
                let key = field(&args["space"], symbolic_key, invalid)?;
                Ok((query, key))
            })
            .transpose()?;
        let available = self.wiki_cli(&["space", "list"], cancel).await?;
        if available.exit_code != 0 {
            return Ok(available);
        }
        let available: Value = json_object(&available.output)?.into();
        let error = "Wiki space list is unavailable or too large";
        let spaces = array(&available["spaces"], error)?;
        if spaces.len() > 32 {
            return Err(ToolFailure::new(error));
        }
        let project = &self.scope.tracker.project_id;
        let mut linked = Vec::new();
        for space in spaces {
            let key = field(
                &space["key"],
                symbolic_key,
                "Wiki returned an invalid space",
            )?;
            if search.is_some_and(|(_, selected)| selected != key) {
                continue;
            }
            match self.wiki_project_linked(key, cancel).await? {
                Ok(false) => continue,
                Ok(true) => linked.push(json!({"key":key,"name":space["name"]})),
                Err(reply) => return Ok(reply),
            }
        }
        let Some((query, key)) = search else {
            return Ok(CliReply::json(
                json!({"project_id":project,"spaces":linked}),
            ));
        };
        if linked.is_empty() {
            return Err(ToolFailure::new(invalid));
        }
        let offset = page_offset(args)?.to_string();
        self.wiki_cli(
            &[
                "search", "query", "--space", key, "--limit", "20", "--offset", &offset, "--",
                query,
            ],
            cancel,
        )
        .await
    }

    async fn planning_refusal(
        &self,
        cancel: &CancelToken,
    ) -> Result<Option<CliReply>, ToolFailure> {
        let current = self.context(cancel).await?;
        if current.exit_code != 0 {
            return Ok(Some(current));
        }
        let context: Value = self.verify_context(&current.output)?.into();
        if !matches!(context["stage"].as_str(), Some("Analysis" | "Architecture"))
            || context["status"] != "InProgress"
            || self.scope.tracker.forge_session_id.is_some()
        {
            return Err(ToolFailure::new(
                "Project source reads require the current active Analysis or Architecture assignment",
            ));
        }
        Ok(None)
    }

    async fn wiki_project_linked(
        &self,
        key: &str,
        cancel: &CancelToken,
    ) -> Result<Result<bool, CliReply>, ToolFailure> {
        let mut offset = 0u32;
        let limit = WIKI_LINK_PAGE.to_string();
        loop {
            let reply = self
                .wiki_cli(
                    &[
                        "space",
                        "project-contexts",
                        key,
                        "--limit",
                        &limit,
                        "--offset",
                        &offset.to_string(),
                    ],
                    cancel,
                )
                .await?;
            if reply.exit_code != 0 {
                return Ok(Err(reply));
            }
            let page: Value = json_object(&reply.output)?.into();
            let invalid = "Wiki returned invalid project links";
            let projects = array(&page["projects"], invalid)?;
            let more = page["has_more"]
                .as_bool()
                .ok_or_else(|| ToolFailure::new(invalid))?;
            if projects.iter().any(|entry| {
                entry["lifecycle"]["project"]["project_id"] == self.scope.tracker.project_id
                    && entry["lifecycle"]["archived"] == false
            }) {
                return Ok(Ok(true));
            }
            if !more {
                return Ok(Ok(false));
            }
            offset = offset
                .checked_add(WIKI_LINK_PAGE)
                .ok_or_else(|| ToolFailure::new(invalid))?;
        }
    }
}

fn repository_name(value: &str) -> bool {
    value.split_once('/').is_some_and(|(namespace, name)| {
        [namespace, name].iter().all(|part| {
            part.as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        })
    })
}

fn source_path(args: &Value, required: bool) -> Result<&str, ToolFailure> {
    let invalid = "Invalid repository path";
    let path = match args.get("path") {
        None => "",
        Some(path) => path.as_str().ok_or_else(|| ToolFailure::new(invalid))?,
    };
    if path.is_empty() && !required {
        return Ok(path);
    }
    if path.encode_utf16().count() > 1024
        || path.chars().any(|ch| ch == '\\' || ch.is_control())
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(ToolFailure::new(invalid));
    }
    Ok(path)
}

fn page_offset(args: &Value) -> Result<u32, ToolFailure> {
    args.get("offset").map_or(Ok(0), |offset| {
        offset
            .as_u64()
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or_else(|| ToolFailure::new("Use a nonnegative page offset"))
    })
}
