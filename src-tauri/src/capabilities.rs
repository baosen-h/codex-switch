use crate::agent_writer::{
    resolve_claude_dir, resolve_codex_dir, resolve_gemini_dir, AGENT_CLAUDE, AGENT_CODEX,
    AGENT_GEMINI,
};
use crate::app_config::APP_HOME_DIR;
use crate::database::Database;
use crate::error::AppError;
use crate::models::{
    CapabilitiesState, CapabilityCounts, CapabilitySyncResult, CapabilityTargets,
    CodexPluginMarketplaceRepairResult, ConfigValue, McpPreset, McpServer, McpTestResult, McpTool,
    Skill, SyncTargetResult,
};
use keyring::Entry;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CREDENTIAL_SERVICE: &str = "codex-switch-mcp";
const MCP_TIMEOUT: Duration = Duration::from_secs(45);
const CODEX_PLUGIN_REPOSITORY_URL: &str = "https://github.com/openai/plugins.git";
const CODEX_FULL_PLUGIN_MARKETPLACE_NAME: &str = "openai-plugins-local";
const CODEX_FULL_PLUGIN_MARKETPLACE_DISPLAY_NAME: &str = "OpenAI Plugins Local";
const CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME: &str = "openai-bundled";
const CODEX_WINDOWS_APP_PACKAGE_NAME: &str = "OpenAI.Codex";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
const BUILTIN_SKILL_NAMES: &[&str] = &[
    "imagegen",
    "openai-docs",
    "plugin-creator",
    "skill-creator",
    "skill-installer",
];

pub fn state(db: &Database) -> Result<CapabilitiesState, AppError> {
    discover_local_capabilities(db)?;
    remove_missing_external_skills(db)?;
    let servers = db.mcp_servers()?;
    let skills = db.skills()?;
    let available_targets = available_targets(db)?;
    Ok(CapabilitiesState {
        mcp_counts: counts_for_mcp(&servers, db)?,
        skill_counts: counts_for_skills(&skills, db)?,
        mcp_presets: db.mcp_presets()?,
        mcp_servers: redact_servers(servers),
        skills,
        available_targets,
    })
}

fn discover_local_capabilities(db: &Database) -> Result<(), AppError> {
    let settings = db.settings()?;
    let codex_dir = resolve_codex_dir(&settings.codex_config_dir);
    let claude_dir = resolve_claude_dir(&settings.claude_config_dir);
    let gemini_dir = resolve_gemini_dir(&settings.gemini_config_dir);
    let claude_config = if claude_dir.file_name().and_then(|name| name.to_str()) == Some(".claude")
    {
        claude_dir
            .parent()
            .unwrap_or(&claude_dir)
            .join(".claude.json")
    } else {
        claude_dir.join(".claude.json")
    };

    discover_mcp_file(db, &codex_dir.join("config.toml"), AGENT_CODEX)?;
    discover_mcp_file(db, &claude_config, AGENT_CLAUDE)?;
    discover_mcp_file(db, &gemini_dir.join("settings.json"), AGENT_GEMINI)?;
    let system_skill_overrides = read_codex_skill_config(&codex_dir.join("config.toml"))?;
    discover_skill_root_as(
        db,
        &system_skill_root(),
        AGENT_CODEX,
        "system",
        "reference",
        &system_skill_overrides,
    )?;
    discover_skill_root(db, &switcher_skill_root(), AGENT_CODEX)?;
    discover_skill_root_as(
        db,
        &app_data_dir()?.join("skills"),
        AGENT_CODEX,
        "app",
        "copy",
        &BTreeMap::new(),
    )?;
    discover_skill_root(db, &codex_skill_root(), AGENT_CODEX)?;
    discover_skill_root(db, &claude_dir.join("skills"), AGENT_CLAUDE)?;
    discover_skill_root(db, &gemini_dir.join("skills"), AGENT_GEMINI)?;
    Ok(())
}

fn discover_mcp_file(db: &Database, path: &Path, agent: &str) -> Result<(), AppError> {
    let Some(servers) = (match read_mcp_map(path, agent) {
        Ok(servers) => servers,
        Err(_) => None,
    }) else {
        return Ok(());
    };
    let mut existing = db.mcp_servers()?;
    for (target_key, spec) in servers {
        let Some(mut discovered) = mcp_from_spec(&target_key, &spec, agent) else {
            continue;
        };
        if let Some(server) = existing.iter_mut().find(|item| {
            item.target_key.eq_ignore_ascii_case(&target_key)
                || item.name.eq_ignore_ascii_case(&discovered.name)
        }) {
            let changed = set_target(&mut server.targets, agent);
            if changed {
                *server = db.save_mcp_server(server.clone())?;
            }
        } else {
            discovered = db.save_mcp_server(discovered)?;
            existing.push(discovered);
        }
    }
    Ok(())
}

fn read_mcp_map(path: &Path, agent: &str) -> Result<Option<Map<String, Value>>, AppError> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(None);
    };
    if agent == AGENT_CODEX {
        let root: toml::Value = toml::from_str(&text)
            .map_err(|error| AppError::message(format!("Invalid Codex TOML: {error}")))?;
        let value = serde_json::to_value(root)?;
        Ok(value.get("mcp_servers").and_then(Value::as_object).cloned())
    } else {
        let root: Value = serde_json::from_str(&text)
            .map_err(|error| AppError::message(format!("Invalid agent MCP JSON: {error}")))?;
        Ok(root.get("mcpServers").and_then(Value::as_object).cloned())
    }
}

fn mcp_from_spec(target_key: &str, spec: &Value, agent: &str) -> Option<McpServer> {
    let object = spec.as_object()?;
    let command = object
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = object
        .get("httpUrl")
        .or_else(|| object.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let transport = match object.get("type").and_then(Value::as_str) {
        Some("sse") => "sse",
        Some("http") | Some("streamable-http") => "http",
        _ if !command.is_empty() => "stdio",
        _ if !url.is_empty() => "http",
        _ => return None,
    }
    .to_string();
    let config_values = |value: Option<&Value>| {
        value
            .and_then(Value::as_object)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|(key, value)| {
                        Some((
                            key.clone(),
                            ConfigValue {
                                value: value.as_str()?.to_string(),
                                secret: false,
                                credential_id: String::new(),
                                template: String::new(),
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut targets = CapabilityTargets::default();
    set_target(&mut targets, agent);
    Some(McpServer {
        id: String::new(),
        target_key: target_key.to_string(),
        name: target_key.to_string(),
        description: "Imported from local agent configuration".to_string(),
        transport,
        command,
        args: object
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        working_directory: object
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        url,
        env: config_values(object.get("env")),
        headers: config_values(object.get("http_headers").or_else(|| object.get("headers"))),
        targets,
        last_test_status: String::new(),
        last_test_error: String::new(),
        last_test_at: String::new(),
        cached_tools: Vec::new(),
        created_at: String::new(),
        updated_at: String::new(),
    })
}

fn discover_skill_root(db: &Database, root: &Path, agent: &str) -> Result<(), AppError> {
    discover_skill_root_as(db, root, agent, "external", "reference", &BTreeMap::new())
}

fn discover_skill_root_as(
    db: &Database,
    root: &Path,
    agent: &str,
    source_kind: &str,
    sync_mode: &str,
    codex_overrides: &BTreeMap<String, bool>,
) -> Result<(), AppError> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut existing = db.skills()?;
    let mut skill_dirs = Vec::new();
    collect_skill_dirs(root, &mut skill_dirs)?;
    for path in skill_dirs {
        let Ok((name, description, instructions)) = read_skill_md(&path) else {
            continue;
        };
        if is_shadow_builtin_skill(&path, &name) {
            continue;
        }
        if let Some(skill) = existing
            .iter_mut()
            .find(|item| item.name.eq_ignore_ascii_case(&name))
        {
            let mut changed = !agent.is_empty() && set_target(&mut skill.targets, agent);
            if agent == AGENT_CODEX {
                let skill_md = path.join("SKILL.md").to_string_lossy().to_string();
                if let Some(enabled) = codex_overrides
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&skill_md))
                    .map(|(_, value)| *value)
                {
                    changed |= skill.targets.codex != enabled;
                    skill.targets.codex = enabled;
                }
            }
            if changed {
                *skill = db.save_skill(skill.clone())?;
            }
        } else {
            let mut targets = CapabilityTargets::default();
            if !agent.is_empty() {
                set_target(&mut targets, agent);
            }
            if agent == AGENT_CODEX {
                let skill_md = path.join("SKILL.md").to_string_lossy().to_string();
                if let Some(enabled) = codex_overrides
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&skill_md))
                    .map(|(_, value)| *value)
                {
                    targets.codex = enabled;
                }
            }
            let saved = db.save_skill(Skill {
                id: String::new(),
                name,
                description,
                instructions,
                source_path: path.to_string_lossy().to_string(),
                source_kind: source_kind.to_string(),
                sync_mode: sync_mode.to_string(),
                targets,
                created_at: String::new(),
                updated_at: String::new(),
            })?;
            existing.push(saved);
        }
    }
    Ok(())
}

fn collect_skill_dirs(root: &Path, output: &mut Vec<PathBuf>) -> Result<(), AppError> {
    if root.join("SKILL.md").is_file() {
        output.push(root.to_path_buf());
        return Ok(());
    }
    for entry in fs::read_dir(root)?.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some(".system") {
                continue;
            }
            collect_skill_dirs(&path, output)?;
        }
    }
    Ok(())
}

fn set_target(targets: &mut CapabilityTargets, agent: &str) -> bool {
    let target = match agent {
        AGENT_CODEX => &mut targets.codex,
        AGENT_CLAUDE => &mut targets.claude,
        AGENT_GEMINI => &mut targets.gemini,
        _ => return false,
    };
    let changed = !*target;
    *target = true;
    changed
}

pub fn save_server(
    db: &Database,
    server: McpServer,
) -> Result<(McpServer, CapabilitySyncResult), AppError> {
    validate_server(db, &server)?;
    let existing = if server.id.trim().is_empty() {
        None
    } else {
        db.mcp_servers()?
            .into_iter()
            .find(|item| item.id == server.id)
    };
    let mut secured = server;
    secure_config_values(&mut secured, existing.as_ref())?;
    let saved = db.save_mcp_server(secured)?;
    let sync = sync_mcp(db, None)?;
    Ok((redact_server(saved), sync))
}

pub fn save_preset(db: &Database, mut preset: McpPreset) -> Result<McpPreset, AppError> {
    preset.env.values_mut().for_each(clear_secret_value);
    preset.headers.values_mut().for_each(clear_secret_value);
    db.save_mcp_preset(preset)
}

pub fn delete_preset(db: &Database, id: &str) -> Result<(), AppError> {
    db.delete_mcp_preset(id)
}

pub fn delete_server(db: &Database, id: &str) -> Result<CapabilitySyncResult, AppError> {
    let Some(server) = db.delete_mcp_server_record(id)? else {
        return Ok(CapabilitySyncResult {
            results: Vec::new(),
        });
    };
    let result = sync_mcp(db, None)?;
    // Credentials intentionally remain while the deletion backup exists.
    let _ = server;
    Ok(result)
}

pub fn prepare_server_test(db: &Database, mut server: McpServer) -> Result<McpServer, AppError> {
    validate_server(db, &server)?;
    resolve_config_secrets(&mut server)?;
    expand_server(db, &mut server)?;
    Ok(server)
}

pub fn run_server_test(server: &McpServer) -> Result<McpTestResult, AppError> {
    let tested_at = now_string();
    match server.transport.as_str() {
        "stdio" => test_stdio(server, &tested_at),
        "http" => test_http(server, false, &tested_at),
        "sse" => test_http(server, true, &tested_at),
        _ => Err(AppError::message("Unsupported MCP transport")),
    }
}

pub fn record_server_test(
    db: &Database,
    server_id: &str,
    result: &McpTestResult,
) -> Result<(), AppError> {
    if !server_id.trim().is_empty() {
        db.update_mcp_test(server_id, &result.status, &result.error, &result.tools)?;
    }
    Ok(())
}

pub fn preview_mcp(db: &Database, mut server: McpServer, agent: &str) -> Result<String, AppError> {
    validate_server(db, &server)?;
    expand_server(db, &mut server)?;
    let spec = server_spec(&server, agent, true)?;
    if agent == AGENT_CODEX {
        let mut table = toml_edit::Table::new();
        table[&server.target_key] = toml_edit::Item::Table(json_to_codex_table(&spec)?);
        let mut doc = toml_edit::DocumentMut::new();
        doc["mcp_servers"] = toml_edit::Item::Table(table);
        Ok(doc.to_string())
    } else {
        Ok(serde_json::to_string_pretty(&json!({
            "mcpServers": { server.target_key: spec }
        }))?)
    }
}

pub fn import_skill(
    db: &Database,
    source_path: &str,
) -> Result<(Skill, CapabilitySyncResult), AppError> {
    let path = PathBuf::from(source_path);
    let (name, description, instructions) = read_skill_md(&path)?;
    if is_shadow_builtin_skill(&path, &name) {
        return Err(AppError::message(format!(
            "{name} is already provided as a built-in Skill"
        )));
    }
    let skill = Skill {
        id: String::new(),
        name,
        description,
        instructions,
        source_path: path.to_string_lossy().to_string(),
        source_kind: "external".to_string(),
        sync_mode: "reference".to_string(),
        targets: CapabilityTargets::default(),
        created_at: String::new(),
        updated_at: String::new(),
    };
    save_skill(db, skill)
}

pub fn save_skill(
    db: &Database,
    mut skill: Skill,
) -> Result<(Skill, CapabilitySyncResult), AppError> {
    if skill.source_kind == "system" {
        let mut existing = db
            .skills()?
            .into_iter()
            .find(|item| item.id == skill.id && item.source_kind == "system")
            .ok_or_else(|| AppError::message("System Skill was not found"))?;
        existing.targets.codex = skill.targets.codex;
        existing.targets.claude = false;
        existing.targets.gemini = false;
        save_system_skill_config(db, &existing)?;
        let saved = db.save_skill(existing)?;
        return Ok((saved, sync_skills(db)?));
    }
    validate_skill(db, &skill)?;
    if skill.id.trim().is_empty() {
        skill.id = Uuid::new_v4().to_string();
    }
    if skill.source_kind == "app" && skill.sync_mode == "copy" {
        let source = Path::new(&skill.source_path);
        if !source.join("SKILL.md").is_file() {
            return Err(AppError::message(format!(
                "Skill source is missing: {}",
                skill.name
            )));
        }
        write_skill_md_metadata_only(source, &skill)?;
    } else if skill.source_kind == "app" {
        let target = app_data_dir()?.join("skills").join(&skill.name);
        if skill.source_path.trim().is_empty() {
            skill.source_path = target.to_string_lossy().to_string();
        }
        write_skill_md(Path::new(&skill.source_path), &skill)?;
    } else {
        write_skill_md(Path::new(&skill.source_path), &skill)?;
    }
    let saved = db.save_skill(skill)?;
    let sync = sync_skills(db)?;
    Ok((saved, sync))
}

pub fn delete_skill(db: &Database, id: &str) -> Result<CapabilitySyncResult, AppError> {
    let skill = db.skills()?.into_iter().find(|item| item.id == id);
    let mut trash_path = String::new();
    if let Some(ref item) = skill {
        if item.source_kind == "system" {
            return Err(AppError::message("System Skills cannot be deleted"));
        }
        remove_skill_targets(db, item)?;
        if item.source_kind == "app" {
            let source = PathBuf::from(&item.source_path);
            if source.exists() {
                let trash =
                    unique_trash_path(&app_data_dir()?.join("trash").join("skills").join(format!(
                        "{}-{}",
                        sanitize_segment(&item.name),
                        item.id
                    )));
                if let Some(parent) = trash.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&source, &trash)?;
                trash_path = trash.to_string_lossy().to_string();
            }
        }
    }
    db.delete_skill_record(id, &trash_path)?;
    sync_skills(db)
}

pub fn preview_skill(skill: &Skill) -> Result<String, AppError> {
    validate_skill_shape(skill)?;
    Ok(render_skill_md(skill))
}

pub fn sync_mcp(db: &Database, only_id: Option<&str>) -> Result<CapabilitySyncResult, AppError> {
    let servers = db.mcp_servers()?;
    let settings = db.settings()?;
    let mut results = Vec::new();
    for agent in [AGENT_CODEX, AGENT_CLAUDE, AGENT_GEMINI] {
        let result = sync_mcp_agent(&servers, &settings, agent, only_id);
        let (status, error) = match &result {
            Ok(hash) => {
                db.set_sync_state("mcp", agent, hash, "ok", "")?;
                ("ok".to_string(), String::new())
            }
            Err(error) => {
                db.set_sync_state("mcp", agent, "", "error", &error.to_string())?;
                ("error".to_string(), error.to_string())
            }
        };
        results.push(SyncTargetResult {
            agent: agent.to_string(),
            status,
            error,
        });
    }
    Ok(CapabilitySyncResult { results })
}

pub fn sync_skills(db: &Database) -> Result<CapabilitySyncResult, AppError> {
    reconcile_copied_skill_metadata(db)?;
    let skills = db.skills()?;
    let settings = db.settings()?;
    let mut results = Vec::new();
    for agent in [AGENT_CODEX, AGENT_CLAUDE, AGENT_GEMINI] {
        let result = sync_skill_agent(&skills, &settings, agent);
        let (status, error) = match &result {
            Ok(hash) => {
                db.set_sync_state("skill", agent, hash, "ok", "")?;
                ("ok".to_string(), String::new())
            }
            Err(error) => {
                db.set_sync_state("skill", agent, "", "error", &error.to_string())?;
                ("error".to_string(), error.to_string())
            }
        };
        results.push(SyncTargetResult {
            agent: agent.to_string(),
            status,
            error,
        });
    }
    Ok(CapabilitySyncResult { results })
}

pub fn repair_codex_plugin_marketplace(
    db: &Database,
) -> Result<CodexPluginMarketplaceRepairResult, AppError> {
    let bundled_result = repair_codex_bundled_plugin_marketplace(db)
        .unwrap_or_else(codex_bundled_plugin_marketplace_skipped_result);
    let full_result = repair_full_codex_plugin_marketplace(db)?;
    Ok(merge_codex_plugin_repair_results(vec![
        bundled_result,
        full_result,
    ]))
}

fn repair_full_codex_plugin_marketplace(
    db: &Database,
) -> Result<CodexPluginMarketplaceRepairResult, AppError> {
    let settings = db.settings()?;
    let codex_dir = resolve_codex_dir(&settings.codex_config_dir);
    let config_path = codex_dir.join("config.toml");
    let before = list_codex_plugin_marketplaces()?;
    let local_marketplace_dir = prepare_full_codex_plugin_marketplace(&codex_dir)?;
    if has_codex_plugin_marketplace(&before, CODEX_FULL_PLUGIN_MARKETPLACE_NAME) {
        return Ok(CodexPluginMarketplaceRepairResult {
            already_configured: true,
            changed: true,
            marketplace: CODEX_FULL_PLUGIN_MARKETPLACE_NAME.to_string(),
            backup_path: String::new(),
            source_path: CODEX_PLUGIN_REPOSITORY_URL.to_string(),
            target_path: local_marketplace_dir.to_string_lossy().to_string(),
            output: before,
        });
    }

    let backup_path = backup_codex_config(&config_path)?;
    let add_output = add_local_codex_plugin_marketplace(&local_marketplace_dir)?;
    let after = list_codex_plugin_marketplaces()?;
    if !has_codex_plugin_marketplace(&after, CODEX_FULL_PLUGIN_MARKETPLACE_NAME) {
        return Err(AppError::message(format!(
            "Codex CLI did not register the full plugin marketplace. Output: {add_output}"
        )));
    }
    Ok(CodexPluginMarketplaceRepairResult {
        already_configured: false,
        changed: true,
        marketplace: CODEX_FULL_PLUGIN_MARKETPLACE_NAME.to_string(),
        backup_path: backup_path.to_string_lossy().to_string(),
        source_path: CODEX_PLUGIN_REPOSITORY_URL.to_string(),
        target_path: local_marketplace_dir.to_string_lossy().to_string(),
        output: after,
    })
}

fn repair_codex_bundled_plugin_marketplace(
    db: &Database,
) -> Result<CodexPluginMarketplaceRepairResult, AppError> {
    let settings = db.settings()?;
    let codex_dir = resolve_codex_dir(&settings.codex_config_dir);
    let config_path = codex_dir.join("config.toml");
    let source = find_installed_codex_bundled_plugin_marketplace()?;
    let target = codex_dir
        .join("plugins")
        .join(CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME);
    let before = list_codex_plugin_marketplaces()?;

    sync_bundled_plugin_marketplace(&source, &target)?;
    if has_codex_plugin_marketplace(&before, CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME) {
        return Ok(codex_bundled_plugin_marketplace_refreshed_result(
            &source, &target, before,
        ));
    }

    let backup_path = backup_codex_config(&config_path)?;
    let after = register_codex_bundled_plugin_marketplace(&target)?;
    Ok(CodexPluginMarketplaceRepairResult {
        already_configured: false,
        changed: true,
        marketplace: CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME.to_string(),
        backup_path: backup_path.to_string_lossy().to_string(),
        source_path: source.to_string_lossy().to_string(),
        target_path: target.to_string_lossy().to_string(),
        output: after,
    })
}

fn register_codex_bundled_plugin_marketplace(target: &Path) -> Result<String, AppError> {
    let add_output = add_local_codex_plugin_marketplace(target)?;
    let after = list_codex_plugin_marketplaces()?;
    if has_codex_plugin_marketplace(&after, CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME) {
        return Ok(after);
    }
    Err(AppError::message(format!(
        "Codex CLI did not register the bundled plugin marketplace. Output: {add_output}"
    )))
}

fn codex_bundled_plugin_marketplace_refreshed_result(
    source: &Path,
    target: &Path,
    output: String,
) -> CodexPluginMarketplaceRepairResult {
    CodexPluginMarketplaceRepairResult {
        already_configured: true,
        changed: true,
        marketplace: CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME.to_string(),
        backup_path: String::new(),
        source_path: source.to_string_lossy().to_string(),
        target_path: target.to_string_lossy().to_string(),
        output,
    }
}

fn merge_codex_plugin_repair_results(
    results: Vec<CodexPluginMarketplaceRepairResult>,
) -> CodexPluginMarketplaceRepairResult {
    let already_configured = results.iter().all(|result| result.already_configured);
    let changed = results.iter().any(|result| result.changed);
    let marketplace = results
        .iter()
        .map(|result| result.marketplace.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let backup_path = results
        .iter()
        .map(|result| result.backup_path.as_str())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let source_path = results
        .iter()
        .map(|result| result.source_path.as_str())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let target_path = results
        .iter()
        .map(|result| result.target_path.as_str())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let output = results
        .into_iter()
        .map(|result| result.output)
        .collect::<Vec<_>>()
        .join("\n");
    CodexPluginMarketplaceRepairResult {
        already_configured,
        changed,
        marketplace,
        backup_path,
        source_path,
        target_path,
        output,
    }
}

fn codex_bundled_plugin_marketplace_skipped_result(
    error: AppError,
) -> CodexPluginMarketplaceRepairResult {
    CodexPluginMarketplaceRepairResult {
        already_configured: false,
        changed: false,
        marketplace: CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME.to_string(),
        backup_path: String::new(),
        source_path: String::new(),
        target_path: String::new(),
        output: format!("Skipped bundled plugin repair: {error}"),
    }
}

fn list_codex_plugin_marketplaces() -> Result<String, AppError> {
    let output = codex_plugin_marketplace_command(["marketplace", "list"])?;
    if output.status.success() {
        return Ok(command_text(&output));
    }
    Err(AppError::message(format!(
        "Failed to list Codex plugin marketplaces: {}",
        command_text(&output)
    )))
}

fn add_local_codex_plugin_marketplace(path: &Path) -> Result<String, AppError> {
    let output = codex_plugin_marketplace_command([
        OsStr::new("marketplace"),
        OsStr::new("add"),
        path.as_os_str(),
    ])?;
    if output.status.success() {
        return Ok(command_text(&output));
    }
    Err(AppError::message(format!(
        "Failed to add the full Codex plugin marketplace: {}",
        command_text(&output)
    )))
}

fn codex_plugin_marketplace_command<I, S>(args: I) -> Result<std::process::Output, AppError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let executable = resolve_command("codex");
    let mut command = Command::new(executable);
    command.arg("plugin");
    for arg in args {
        command.arg(arg);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
        .output()
        .map_err(|error| AppError::message(format!("Failed to run Codex CLI: {error}")))
}

fn has_codex_plugin_marketplace(output: &str, expected_name: &str) -> bool {
    output
        .lines()
        .any(|line| line.split_whitespace().next() == Some(expected_name))
}

fn prepare_full_codex_plugin_marketplace(codex_dir: &Path) -> Result<PathBuf, AppError> {
    let target = codex_dir
        .join("plugins")
        .join(CODEX_FULL_PLUGIN_MARKETPLACE_NAME);
    if refresh_full_codex_plugin_marketplace(codex_dir, &target).is_ok() {
        ensure_full_marketplace_manifest(&target)?;
        return Ok(target);
    }

    if target.is_dir() {
        ensure_full_marketplace_manifest(&target)?;
        return Ok(target);
    }

    let cached_plugins = codex_dir.join(".tmp").join("plugins");
    if is_full_openai_plugins_checkout(&cached_plugins) {
        copy_directory(&cached_plugins, &target)?;
        ensure_full_marketplace_manifest(&target)?;
        return Ok(target);
    }

    clone_openai_plugins_repository(&target)?;
    ensure_full_marketplace_manifest(&target)?;
    Ok(target)
}

fn refresh_full_codex_plugin_marketplace(codex_dir: &Path, target: &Path) -> Result<(), AppError> {
    let plugins_dir = codex_dir.join("plugins");
    fs::create_dir_all(&plugins_dir)?;
    let temp = codex_dir
        .join("plugins")
        .join(format!(".openai-plugins-refresh-{}", Uuid::new_v4()));
    if let Err(error) = clone_openai_plugins_repository(&temp) {
        remove_directory_if_exists(&temp)?;
        return Err(error);
    }
    ensure_full_marketplace_manifest(&temp)?;
    replace_directory(&temp, target)
}

fn sync_bundled_plugin_marketplace(source: &Path, target: &Path) -> Result<(), AppError> {
    ensure_bundled_marketplace(source)?;
    if target.is_dir() {
        fs::remove_dir_all(target)?;
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    copy_directory(source, target)?;
    ensure_bundled_marketplace(target)?;
    Ok(())
}

fn ensure_bundled_marketplace(root: &Path) -> Result<(), AppError> {
    let manifest_path = root
        .join(".agents")
        .join("plugins")
        .join("marketplace.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)
        .map_err(|error| AppError::message(format!("Invalid bundled marketplace: {error}")))?;
    if manifest.get("name").and_then(Value::as_str) != Some(CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME) {
        return Err(AppError::message(format!(
            "Bundled marketplace has unexpected name at {}",
            manifest_path.to_string_lossy()
        )));
    }
    if !root.join("plugins").is_dir() {
        return Err(AppError::message(format!(
            "Bundled marketplace is missing plugins directory at {}",
            root.to_string_lossy()
        )));
    }
    Ok(())
}

fn find_installed_codex_bundled_plugin_marketplace() -> Result<PathBuf, AppError> {
    let install_location = find_installed_codex_app_location()?;
    let bundled = install_location
        .join("app")
        .join("resources")
        .join("plugins")
        .join(CODEX_BUNDLED_PLUGIN_MARKETPLACE_NAME);
    ensure_bundled_marketplace(&bundled)?;
    Ok(bundled)
}

fn find_installed_codex_app_location() -> Result<PathBuf, AppError> {
    #[cfg(windows)]
    {
        let script = format!(
            "(Get-AppxPackage -Name {}).InstallLocation",
            powershell_single_quoted(CODEX_WINDOWS_APP_PACKAGE_NAME)
        );
        let output = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NoLogo", "-Command", &script])
            .output()
            .map_err(|error| {
                AppError::message(format!("Failed to query Codex package: {error}"))
            })?;
        if !output.status.success() {
            return Err(AppError::message(format!(
                "Failed to query Codex package: {}",
                command_text(&output)
            )));
        }
        let location = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if location.is_empty() {
            return Err(AppError::message(
                "OpenAI Codex Desktop package was not found",
            ));
        }
        return Ok(PathBuf::from(location));
    }

    #[cfg(not(windows))]
    {
        Err(AppError::message(
            "Bundled Codex plugin repair is only supported on Windows",
        ))
    }
}

#[cfg(windows)]
fn powershell_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn is_full_openai_plugins_checkout(path: &Path) -> bool {
    path.join(".agents")
        .join("plugins")
        .join("marketplace.json")
        .is_file()
        && path.join("plugins").is_dir()
}

fn ensure_full_marketplace_manifest(root: &Path) -> Result<(), AppError> {
    let manifest_path = root
        .join(".agents")
        .join("plugins")
        .join("marketplace.json");
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path)?).map_err(|error| {
            AppError::message(format!("Invalid plugin marketplace manifest: {error}"))
        })?;

    manifest["name"] = Value::String(CODEX_FULL_PLUGIN_MARKETPLACE_NAME.to_string());
    if !manifest
        .get("interface")
        .is_some_and(|interface| interface.is_object())
    {
        manifest["interface"] = json!({});
    }
    manifest["interface"]["displayName"] =
        Value::String(CODEX_FULL_PLUGIN_MARKETPLACE_DISPLAY_NAME.to_string());

    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

fn clone_openai_plugins_repository(target: &Path) -> Result<(), AppError> {
    let executable = resolve_command("git");
    let output = {
        let mut command = Command::new(executable);
        command
            .args(["clone", "--depth", "1", CODEX_PLUGIN_REPOSITORY_URL])
            .arg(target);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        command.output()
    }
    .map_err(|error| AppError::message(format!("Failed to run git: {error}")))?;

    if output.status.success() {
        return Ok(());
    }
    Err(AppError::message(format!(
        "Failed to clone OpenAI plugins repository: {}",
        command_text(&output)
    )))
}

fn copy_directory(source: &Path, target: &Path) -> Result<(), AppError> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        if source_path.is_dir() {
            copy_directory(&source_path, &target_path)?;
            continue;
        }
        fs::copy(source_path, target_path)?;
    }
    Ok(())
}

fn replace_directory(source: &Path, target: &Path) -> Result<(), AppError> {
    let backup = target.with_file_name(format!(
        ".{}-previous-{}",
        CODEX_FULL_PLUGIN_MARKETPLACE_NAME,
        Uuid::new_v4()
    ));
    if target.is_dir() {
        fs::rename(target, &backup)?;
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(error) = fs::rename(source, target) {
        restore_replaced_directory(&backup, target)?;
        return Err(error.into());
    }
    remove_directory_if_exists(&backup)?;
    Ok(())
}

fn restore_replaced_directory(backup: &Path, target: &Path) -> Result<(), AppError> {
    if !backup.is_dir() {
        return Ok(());
    }
    if target.is_dir() {
        fs::remove_dir_all(target)?;
    }
    fs::rename(backup, target)?;
    Ok(())
}

fn remove_directory_if_exists(path: &Path) -> Result<(), AppError> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

fn backup_codex_config(config_path: &Path) -> Result<PathBuf, AppError> {
    let backup_path = config_path.with_file_name(format!(
        "config.toml.codex-switch-plugin-marketplace-backup-{}",
        chrono::Utc::now().format("%Y%m%d%H%M%S")
    ));
    if config_path.is_file() {
        fs::copy(config_path, &backup_path)?;
        return Ok(backup_path);
    }
    if let Some(parent) = backup_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&backup_path, b"")?;
    Ok(backup_path)
}

fn command_text(output: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    text.trim().to_string()
}

fn reconcile_copied_skill_metadata(db: &Database) -> Result<(), AppError> {
    for mut skill in db.skills()? {
        if skill.source_kind != "app" || skill.sync_mode != "copy" {
            continue;
        }
        let source = PathBuf::from(&skill.source_path);
        let Some(metadata) = read_skill_json_metadata(&source) else {
            continue;
        };
        let mut changed = false;
        if should_prefer_package_skill_name(&skill.name, &metadata.name) {
            skill.name = metadata.name;
            changed = true;
        }
        if skill.description.trim().is_empty() && !metadata.description.trim().is_empty() {
            skill.description = metadata.description;
            changed = true;
        }
        if changed {
            write_skill_md_metadata_only(&source, &skill)?;
            db.save_skill(skill)?;
        }
    }
    Ok(())
}

fn available_targets(db: &Database) -> Result<CapabilityTargets, AppError> {
    let settings = db.settings()?;
    Ok(CapabilityTargets {
        codex: resolve_codex_dir(&settings.codex_config_dir).exists()
            || codex_skill_root().parent().is_some_and(Path::exists),
        claude: resolve_claude_dir(&settings.claude_config_dir).exists(),
        gemini: resolve_gemini_dir(&settings.gemini_config_dir).exists(),
    })
}

fn codex_skill_root() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agents")
        .join("skills")
}

fn system_skill_root() -> PathBuf {
    switcher_skill_root().join(".system")
}

fn switcher_skill_root() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex-switcher")
        .join("skills")
}

fn validate_server(db: &Database, server: &McpServer) -> Result<(), AppError> {
    let name = server.name.trim();
    if name.is_empty() {
        return Err(AppError::message("MCP server name is required"));
    }
    if db
        .mcp_servers()?
        .iter()
        .any(|item| item.id != server.id && item.name.eq_ignore_ascii_case(name))
    {
        return Err(AppError::message(
            "An MCP server with this name already exists",
        ));
    }
    match server.transport.as_str() {
        "stdio" if server.command.trim().is_empty() => Err(AppError::message(
            "Command is required for stdio MCP servers",
        )),
        "http" | "sse" if server.url.trim().is_empty() => {
            Err(AppError::message("URL is required for remote MCP servers"))
        }
        "stdio" | "http" | "sse" => Ok(()),
        _ => Err(AppError::message("Transport must be stdio, http, or sse")),
    }
}

fn validate_skill(db: &Database, skill: &Skill) -> Result<(), AppError> {
    validate_skill_shape(skill)?;
    if db
        .skills()?
        .iter()
        .any(|item| item.id != skill.id && item.name.eq_ignore_ascii_case(skill.name.trim()))
    {
        return Err(AppError::message("A Skill with this name already exists"));
    }
    Ok(())
}

fn validate_skill_shape(skill: &Skill) -> Result<(), AppError> {
    let name = skill.name.trim();
    if name.is_empty() {
        return Err(AppError::message("Skill name is required"));
    }
    if skill.instructions.trim().is_empty() {
        return Err(AppError::message("Skill instructions are required"));
    }
    if !filesystem_safe_name(name) {
        return Err(AppError::message(
            "Skill name is not safe for a folder name",
        ));
    }
    Ok(())
}

fn filesystem_safe_name(name: &str) -> bool {
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "LPT1", "LPT2", "LPT3",
    ];
    !name.is_empty()
        && name == name.trim()
        && !name.ends_with('.')
        && !name
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        && !reserved.iter().any(|item| item.eq_ignore_ascii_case(name))
}

fn secure_config_values(
    server: &mut McpServer,
    existing: Option<&McpServer>,
) -> Result<(), AppError> {
    for (scope, values) in [("env", &mut server.env), ("header", &mut server.headers)] {
        for (key, item) in values {
            if !item.secret {
                item.credential_id.clear();
                continue;
            }
            if item.credential_id.trim().is_empty() {
                item.credential_id = format!("mcp:{}:{}:{}", server.id, scope, key);
            }
            if item.value.is_empty() {
                if existing
                    .and_then(|old| {
                        let map = if scope == "env" {
                            &old.env
                        } else {
                            &old.headers
                        };
                        map.get(key)
                    })
                    .is_none()
                {
                    return Err(AppError::message(format!(
                        "Secret value is required for {key}"
                    )));
                }
                continue;
            }
            credential_entry(&item.credential_id)?
                .set_password(&item.value)
                .map_err(|error| {
                    AppError::message(format!("Secure credential storage is unavailable: {error}"))
                })?;
            item.value.clear();
        }
    }
    Ok(())
}

fn resolve_config_secrets(server: &mut McpServer) -> Result<(), AppError> {
    for values in [&mut server.env, &mut server.headers] {
        for (key, item) in values {
            if item.secret {
                if item.value.is_empty() {
                    item.value = credential_entry(&item.credential_id)?
                        .get_password()
                        .map_err(|_| AppError::message(format!("Secret required: {key}")))?;
                }
            }
        }
    }
    Ok(())
}

fn credential_entry(id: &str) -> Result<Entry, AppError> {
    Entry::new(CREDENTIAL_SERVICE, id).map_err(|error| AppError::message(error.to_string()))
}

fn clear_secret_value(value: &mut ConfigValue) {
    if value.secret {
        value.value.clear();
        value.credential_id.clear();
    }
}

fn redact_servers(servers: Vec<McpServer>) -> Vec<McpServer> {
    servers.into_iter().map(redact_server).collect()
}

fn redact_server(mut server: McpServer) -> McpServer {
    for values in [&mut server.env, &mut server.headers] {
        for item in values.values_mut() {
            if item.secret {
                item.value.clear();
            }
        }
    }
    server
}

fn expand_server(db: &Database, server: &mut McpServer) -> Result<(), AppError> {
    let settings = db.settings()?;
    let home =
        dirs::home_dir().ok_or_else(|| AppError::message("Unable to determine home directory"))?;
    let app_data = app_data_dir()?;
    let expand = |value: &str| -> Result<String, AppError> {
        let mut output = value
            .replace("${HOME}", &home.to_string_lossy())
            .replace("${APP_DATA}", &app_data.to_string_lossy());
        if output.contains("${WORKSPACE}") {
            if settings.default_workspace.trim().is_empty() {
                return Err(AppError::message(
                    "${WORKSPACE} requires a default workspace in Settings",
                ));
            }
            output = output.replace("${WORKSPACE}", &settings.default_workspace);
        }
        if output.contains("${") {
            return Err(AppError::message(format!("Unknown variable in '{value}'")));
        }
        Ok(output)
    };
    server.command = expand(&server.command)?;
    server.args = server
        .args
        .iter()
        .map(|item| expand(item))
        .collect::<Result<_, _>>()?;
    server.working_directory = expand(&server.working_directory)?;
    server.url = expand(&server.url)?;
    for values in [&mut server.env, &mut server.headers] {
        for item in values.values_mut() {
            item.value = expand(&item.value)?;
        }
    }
    Ok(())
}

fn server_spec(server: &McpServer, agent: &str, redact: bool) -> Result<Value, AppError> {
    let values = |source: &BTreeMap<String, ConfigValue>| {
        source
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    Value::String(render_config_value(value, redact)),
                )
            })
            .collect::<Map<_, _>>()
    };
    let mut spec = Map::new();
    match server.transport.as_str() {
        "stdio" => {
            spec.insert("command".to_string(), json!(server.command));
            if !server.args.is_empty() {
                spec.insert("args".to_string(), json!(server.args));
            }
            if !server.env.is_empty() {
                spec.insert("env".to_string(), Value::Object(values(&server.env)));
            }
            if !server.working_directory.trim().is_empty() {
                spec.insert(
                    if agent == AGENT_GEMINI { "cwd" } else { "cwd" }.to_string(),
                    json!(server.working_directory),
                );
            }
            if agent == AGENT_CODEX {
                spec.insert("type".to_string(), json!("stdio"));
            }
        }
        "http" => {
            spec.insert(
                if agent == AGENT_GEMINI {
                    "httpUrl"
                } else {
                    "url"
                }
                .to_string(),
                json!(server.url),
            );
            if agent == AGENT_CODEX {
                spec.insert("type".to_string(), json!("http"));
            }
            if !server.headers.is_empty() {
                spec.insert(
                    if agent == AGENT_CODEX {
                        "http_headers"
                    } else {
                        "headers"
                    }
                    .to_string(),
                    Value::Object(values(&server.headers)),
                );
            }
        }
        "sse" => {
            spec.insert("url".to_string(), json!(server.url));
            if agent == AGENT_CODEX {
                spec.insert("type".to_string(), json!("sse"));
            }
            if !server.headers.is_empty() {
                spec.insert(
                    if agent == AGENT_CODEX {
                        "http_headers"
                    } else {
                        "headers"
                    }
                    .to_string(),
                    Value::Object(values(&server.headers)),
                );
            }
        }
        _ => return Err(AppError::message("Unsupported MCP transport")),
    }
    Ok(Value::Object(spec))
}

fn sync_mcp_agent(
    servers: &[McpServer],
    settings: &crate::models::AppSettings,
    agent: &str,
    _only_id: Option<&str>,
) -> Result<String, AppError> {
    let dir = match agent {
        AGENT_CODEX => resolve_codex_dir(&settings.codex_config_dir),
        AGENT_CLAUDE => resolve_claude_dir(&settings.claude_config_dir),
        _ => resolve_gemini_dir(&settings.gemini_config_dir),
    };
    if !dir.exists() {
        return Err(AppError::message(format!(
            "{agent} config directory is unavailable"
        )));
    }
    let mut output = Map::new();
    for original in servers {
        let enabled = match agent {
            AGENT_CODEX => original.targets.codex,
            AGENT_CLAUDE => original.targets.claude,
            _ => original.targets.gemini,
        };
        if !enabled {
            continue;
        }
        let mut server = original.clone();
        resolve_config_secrets(&mut server)?;
        // Expansion does not need DB after settings are known.
        expand_server_with_settings(settings, &mut server)?;
        output.insert(
            server.target_key.clone(),
            server_spec(&server, agent, false)?,
        );
    }
    if agent == AGENT_CODEX {
        sync_codex_mcp(&dir.join("config.toml"), &output)?;
    } else if agent == AGENT_CLAUDE {
        let path = if dir.file_name().and_then(|name| name.to_str()) == Some(".claude") {
            dir.parent().unwrap_or(&dir).join(".claude.json")
        } else {
            dir.join(".claude.json")
        };
        sync_json_mcp(&path, &output)?;
    } else {
        sync_json_mcp(&dir.join("settings.json"), &output)?;
    }
    Ok(hash_value(&Value::Object(output)))
}

fn expand_server_with_settings(
    settings: &crate::models::AppSettings,
    server: &mut McpServer,
) -> Result<(), AppError> {
    let home =
        dirs::home_dir().ok_or_else(|| AppError::message("Unable to determine home directory"))?;
    let app_data = app_data_dir()?;
    let expand = |value: &str| -> Result<String, AppError> {
        let mut output = value
            .replace("${HOME}", &home.to_string_lossy())
            .replace("${APP_DATA}", &app_data.to_string_lossy());
        if output.contains("${WORKSPACE}") {
            if settings.default_workspace.trim().is_empty() {
                return Err(AppError::message(
                    "${WORKSPACE} requires a default workspace in Settings",
                ));
            }
            output = output.replace("${WORKSPACE}", &settings.default_workspace);
        }
        if output.contains("${") {
            return Err(AppError::message(format!("Unknown variable in '{value}'")));
        }
        Ok(output)
    };
    server.command = expand(&server.command)?;
    server.args = server
        .args
        .iter()
        .map(|item| expand(item))
        .collect::<Result<_, _>>()?;
    server.working_directory = expand(&server.working_directory)?;
    server.url = expand(&server.url)?;
    for values in [&mut server.env, &mut server.headers] {
        for item in values.values_mut() {
            item.value = expand(&item.value)?;
        }
    }
    Ok(())
}

fn sync_codex_mcp(path: &Path, servers: &Map<String, Value>) -> Result<(), AppError> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut doc = if text.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        text.parse::<toml_edit::DocumentMut>()
            .map_err(|error| AppError::message(format!("Invalid Codex TOML: {error}")))?
    };
    if servers.is_empty() {
        doc.as_table_mut().remove("mcp_servers");
    } else {
        let mut table = toml_edit::Table::new();
        for (key, spec) in servers {
            table[key] = toml_edit::Item::Table(json_to_codex_table(spec)?);
        }
        doc["mcp_servers"] = toml_edit::Item::Table(table);
    }
    atomic_write(path, doc.to_string().as_bytes())
}

fn save_system_skill_config(db: &Database, skill: &Skill) -> Result<(), AppError> {
    let settings = db.settings()?;
    let config_path = resolve_codex_dir(&settings.codex_config_dir).join("config.toml");
    let text = fs::read_to_string(&config_path).unwrap_or_default();
    let mut doc = if text.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        text.parse::<toml_edit::DocumentMut>()
            .map_err(|error| AppError::message(format!("Invalid Codex TOML: {error}")))?
    };
    let skill_md = PathBuf::from(&skill.source_path).join("SKILL.md");
    let skill_path = skill_md.to_string_lossy().to_string();
    let mut configs = existing_skill_config_entries(&doc);
    let mut found = false;
    for (path, enabled) in &mut configs {
        if path.eq_ignore_ascii_case(&skill_path) {
            *path = skill_path.clone();
            *enabled = skill.targets.codex;
            found = true;
        }
    }
    if !found {
        configs.push((skill_path, skill.targets.codex));
    }
    write_skill_config_entries(&mut doc, configs);
    atomic_write(&config_path, doc.to_string().as_bytes())
}

fn read_codex_skill_config(path: &Path) -> Result<BTreeMap<String, bool>, AppError> {
    let text = fs::read_to_string(path).unwrap_or_default();
    read_codex_skill_config_from_text(&text)
}

fn read_codex_skill_config_from_text(text: &str) -> Result<BTreeMap<String, bool>, AppError> {
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| AppError::message(format!("Invalid Codex TOML: {error}")))?;
    Ok(existing_skill_config_entries(&doc)
        .into_iter()
        .collect::<BTreeMap<_, _>>())
}

fn existing_skill_config_entries(doc: &toml_edit::DocumentMut) -> Vec<(String, bool)> {
    doc.get("skills")
        .and_then(|item| item.as_table())
        .and_then(|table| table.get("config"))
        .and_then(|item| item.as_array_of_tables())
        .map(|items| {
            items
                .iter()
                .filter_map(|table| {
                    let path = table.get("path")?.as_str()?.to_string();
                    let enabled = table
                        .get("enabled")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true);
                    Some((path, enabled))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn write_skill_config_entries(doc: &mut toml_edit::DocumentMut, entries: Vec<(String, bool)>) {
    if entries.is_empty() {
        if let Some(skills) = doc
            .as_table_mut()
            .get_mut("skills")
            .and_then(|item| item.as_table_mut())
        {
            skills.remove("config");
        }
        return;
    }
    let mut configs = toml_edit::ArrayOfTables::new();
    for (path, enabled) in entries {
        let mut table = toml_edit::Table::new();
        table["path"] = toml_edit::value(path);
        table["enabled"] = toml_edit::value(enabled);
        configs.push(table);
    }
    let skills = doc
        .as_table_mut()
        .entry("skills")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    if !skills.is_table() {
        *skills = toml_edit::Item::Table(toml_edit::Table::new());
    }
    if let Some(table) = skills.as_table_mut() {
        table["config"] = toml_edit::Item::ArrayOfTables(configs);
    }
}

fn json_to_codex_table(spec: &Value) -> Result<toml_edit::Table, AppError> {
    let object = spec
        .as_object()
        .ok_or_else(|| AppError::message("MCP spec must be an object"))?;
    let mut table = toml_edit::Table::new();
    for (key, value) in object {
        match value {
            Value::String(text) => table[key] = toml_edit::value(text),
            Value::Array(items) => {
                let mut array = toml_edit::Array::new();
                for item in items.iter().filter_map(Value::as_str) {
                    array.push(item);
                }
                table[key] = toml_edit::Item::Value(toml_edit::Value::Array(array));
            }
            Value::Object(items) => {
                let mut child = toml_edit::Table::new();
                for (child_key, child_value) in items {
                    if let Some(text) = child_value.as_str() {
                        child[child_key] = toml_edit::value(text);
                    }
                }
                table[key] = toml_edit::Item::Table(child);
            }
            _ => {}
        }
    }
    Ok(table)
}

fn sync_json_mcp(path: &Path, servers: &Map<String, Value>) -> Result<(), AppError> {
    let mut root = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    root.as_object_mut()
        .ok_or_else(|| AppError::message("Agent settings root must be a JSON object"))?
        .insert("mcpServers".to_string(), Value::Object(servers.clone()));
    atomic_write(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

fn sync_skill_agent(
    skills: &[Skill],
    settings: &crate::models::AppSettings,
    agent: &str,
) -> Result<String, AppError> {
    let skill_root = match agent {
        AGENT_CODEX => codex_skill_root(),
        AGENT_CLAUDE => resolve_claude_dir(&settings.claude_config_dir).join("skills"),
        _ => resolve_gemini_dir(&settings.gemini_config_dir).join("skills"),
    };
    let base = skill_root
        .parent()
        .ok_or_else(|| AppError::message(format!("{agent} skill directory is unavailable")))?;
    if agent == AGENT_CODEX {
        fs::create_dir_all(base)?;
    } else if !base.exists() {
        return Err(AppError::message(format!(
            "{agent} config directory is unavailable"
        )));
    }
    fs::create_dir_all(&skill_root)?;
    let managed_index_path = skill_root.join(".codex-switch-managed.json");
    let previous: Vec<String> = fs::read_to_string(&managed_index_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let enabled = skills
        .iter()
        .filter(|skill| skill.source_kind != "system")
        .filter(|skill| match agent {
            AGENT_CODEX => skill.targets.codex,
            AGENT_CLAUDE => skill.targets.claude,
            _ => skill.targets.gemini,
        })
        .collect::<Vec<_>>();
    let desired = enabled
        .iter()
        .map(|skill| skill.name.clone())
        .collect::<Vec<_>>();
    for old in previous {
        if !desired.iter().any(|name| name.eq_ignore_ascii_case(&old)) {
            let target = skill_root.join(old);
            if target.exists() {
                remove_dir_all_context(&target, agent)?;
            }
        }
    }
    for skill in enabled {
        let source = PathBuf::from(&skill.source_path);
        if !source.join("SKILL.md").exists() {
            return Err(AppError::message(format!(
                "Skill source is missing: {}",
                skill.name
            )));
        }
        let target = skill_root.join(&skill.name);
        if same_path(&source, &target) {
            continue;
        }
        if target.exists() {
            remove_dir_all_context(&target, agent)?;
        }
        copy_dir(&source, &target).map_err(|error| {
            AppError::message(format!(
                "Failed to sync Skill '{}' to {agent}: {error}",
                skill.name
            ))
        })?;
        if !target.join("SKILL.md").is_file() {
            return Err(AppError::message(format!(
                "Skill sync failed for {}: copied target has no SKILL.md",
                skill.name
            )));
        }
    }
    atomic_write(
        &managed_index_path,
        serde_json::to_string_pretty(&desired)?.as_bytes(),
    )?;
    Ok(hash_value(&json!(desired)))
}

fn remove_skill_targets(db: &Database, skill: &Skill) -> Result<(), AppError> {
    let settings = db.settings()?;
    for skill_root in [
        codex_skill_root(),
        resolve_claude_dir(&settings.claude_config_dir).join("skills"),
        resolve_gemini_dir(&settings.gemini_config_dir).join("skills"),
    ] {
        let target = skill_root.join(&skill.name);
        if target.exists() && !same_path(Path::new(&skill.source_path), &target) {
            fs::remove_dir_all(target)?;
        }
    }
    Ok(())
}

fn remove_missing_external_skills(db: &Database) -> Result<(), AppError> {
    let missing = db
        .skills()?
        .into_iter()
        .filter(|skill| skill.source_kind == "external" && !Path::new(&skill.source_path).exists())
        .collect::<Vec<_>>();
    for skill in missing {
        remove_skill_targets(db, &skill)?;
        db.delete_skill_record(&skill.id, "")?;
    }
    if !db.skills()?.is_empty() {
        let _ = sync_skills(db);
    }
    Ok(())
}

fn is_hidden_system_skill_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    normalized.contains("/skills/.system/")
        || normalized.ends_with("/skills/.system")
        || normalized.contains("/.codex-switcher/skills/.system/")
}

fn is_shadow_builtin_skill(path: &Path, name: &str) -> bool {
    if !BUILTIN_SKILL_NAMES
        .iter()
        .any(|item| item.eq_ignore_ascii_case(name.trim()))
    {
        return false;
    }
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    normalized.contains("/.codex-switcher/skills/") && !is_hidden_system_skill_path(&normalized)
}

fn read_skill_md(dir: &Path) -> Result<(String, String, String), AppError> {
    let path = dir.join("SKILL.md");
    let text = fs::read_to_string(&path)
        .map_err(|_| AppError::message("Selected folder does not contain a readable SKILL.md"))?;
    parse_skill_md(&text)
}

fn parse_skill_md(text: &str) -> Result<(String, String, String), AppError> {
    let normalized = text.replace("\r\n", "\n");
    if !normalized.starts_with("---\n") {
        return Err(AppError::message(
            "SKILL.md must start with YAML frontmatter",
        ));
    }
    let remainder = &normalized[4..];
    let end = remainder
        .find("\n---\n")
        .ok_or_else(|| AppError::message("SKILL.md frontmatter is not closed"))?;
    let frontmatter = &remainder[..end];
    let instructions = remainder[end + 5..].trim().to_string();
    let mut name = String::new();
    let mut description = String::new();
    for line in frontmatter.lines() {
        if let Some(value) = line.strip_prefix("name:") {
            name = unquote(value.trim());
        }
        if let Some(value) = line.strip_prefix("description:") {
            description = unquote(value.trim());
        }
    }
    let skill = Skill {
        id: String::new(),
        name: name.clone(),
        description: description.clone(),
        instructions: instructions.clone(),
        source_path: String::new(),
        source_kind: "external".to_string(),
        sync_mode: "reference".to_string(),
        targets: CapabilityTargets::default(),
        created_at: String::new(),
        updated_at: String::new(),
    };
    validate_skill_shape(&skill)?;
    Ok((name, description, instructions))
}

fn render_skill_md(skill: &Skill) -> String {
    let mut lines = vec![
        "---".to_string(),
        format!("name: {}", yaml_string(&skill.name)),
    ];
    if !skill.description.trim().is_empty() {
        lines.push(format!("description: {}", yaml_string(&skill.description)));
    }
    lines.push("---".to_string());
    lines.push(String::new());
    lines.push(skill.instructions.trim().to_string());
    lines.push(String::new());
    lines.join("\n")
}

fn write_skill_md(dir: &Path, skill: &Skill) -> Result<(), AppError> {
    fs::create_dir_all(dir)?;
    atomic_write(&dir.join("SKILL.md"), render_skill_md(skill).as_bytes())
}

fn write_skill_md_metadata_only(dir: &Path, skill: &Skill) -> Result<(), AppError> {
    let current = fs::read_to_string(dir.join("SKILL.md"))?;
    let (_, _, body) = parse_skill_md(&current)?;
    let mut lines = vec![
        "---".to_string(),
        format!("name: {}", yaml_string(&skill.name)),
    ];
    if !skill.description.trim().is_empty() {
        lines.push(format!("description: {}", yaml_string(&skill.description)));
    }
    lines.push("---".to_string());
    lines.push(String::new());
    lines.push(body.trim().to_string());
    lines.push(String::new());
    atomic_write(&dir.join("SKILL.md"), lines.join("\n").as_bytes())
}

#[derive(Debug, Deserialize)]
struct SkillJsonMetadata {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
}

fn read_skill_json_metadata(path: &Path) -> Option<SkillJsonMetadata> {
    let text = fs::read_to_string(path.join("skill.json")).ok()?;
    let metadata = serde_json::from_str::<SkillJsonMetadata>(&text).ok()?;
    if metadata.name.trim().is_empty() {
        return None;
    }
    Some(metadata)
}

fn should_prefer_package_skill_name(current_name: &str, package_name: &str) -> bool {
    let current_name = current_name.trim();
    let package_name = package_name.trim();
    if package_name.is_empty() || current_name.eq_ignore_ascii_case(package_name) {
        return false;
    }
    current_name.is_empty()
        || current_name.starts_with("codex-switch-skill-preview-")
        || current_name.eq_ignore_ascii_case("skill")
}

fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn unquote(value: &str) -> String {
    serde_json::from_str::<String>(value).unwrap_or_else(|_| value.to_string())
}

fn test_stdio(server: &McpServer, tested_at: &str) -> Result<McpTestResult, AppError> {
    let executable = resolve_command(&server.command);
    let mut command = stdio_command(&executable, &server.args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !server.working_directory.trim().is_empty() {
        command.current_dir(&server.working_directory);
    }
    for (key, value) in &server.env {
        command.env(key, &value.value);
    }
    let mut child = command.spawn().map_err(|error| {
        AppError::message(format!(
            "Failed to start MCP server '{}': {error}",
            executable.to_string_lossy()
        ))
    })?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::message("MCP stdin is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::message("MCP stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::message("MCP stderr is unavailable"))?;
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let stderr_capture = Arc::clone(&stderr_text);
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut chunk = [0_u8; 4096];
        while let Ok(count) = reader.read(&mut chunk) {
            if count == 0 {
                break;
            }
            if let Ok(mut captured) = stderr_capture.lock() {
                captured.push_str(&String::from_utf8_lossy(&chunk[..count]));
            }
        }
    });
    writeln!(stdin, "{}", initialize_request())?;
    stdin.flush()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                if matches!(value.get("id").and_then(Value::as_i64), Some(1 | 2)) {
                    let _ = tx.send(value);
                }
            }
            line.clear();
        }
    });
    let started = Instant::now();
    let mut response = None;
    while started.elapsed() < MCP_TIMEOUT {
        let remaining = MCP_TIMEOUT.saturating_sub(started.elapsed());
        let Ok(value) = rx.recv_timeout(remaining) else {
            break;
        };
        match value.get("id").and_then(Value::as_i64) {
            Some(1) => {
                writeln!(
                    stdin,
                    "{}",
                    json!({"jsonrpc":"2.0","method":"notifications/initialized"})
                )?;
                writeln!(stdin, "{}", tools_request())?;
                stdin.flush()?;
            }
            Some(2) => {
                response = Some(value);
                break;
            }
            _ => {}
        }
    }
    terminate_process_tree(&mut child);
    match response {
        Some(value) => Ok(success_test(value, tested_at)),
        None => {
            let detail = stderr_text
                .lock()
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "The server did not complete MCP initialization.".to_string());
            Ok(McpTestResult {
                status: "error".to_string(),
                error: format!("Timed out after 45 seconds. {detail}"),
                output: detail,
                tools: Vec::new(),
                tested_at: tested_at.to_string(),
            })
        }
    }
}

fn render_config_value(value: &ConfigValue, redact: bool) -> String {
    let raw = if value.secret && redact {
        "••••••••"
    } else {
        value.value.trim()
    };
    let Some((prefix, suffix)) = value.template.split_once("{value}") else {
        return raw.to_string();
    };
    if suffix.is_empty()
        && !prefix.is_empty()
        && raw
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        return raw.to_string();
    }
    format!("{prefix}{raw}{suffix}")
}

fn terminate_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let mut taskkill = Command::new("taskkill");
        taskkill
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = taskkill.status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn stdio_command(executable: &Path, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        let extension = executable
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let mut command =
            if extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat") {
                let mut shell =
                    Command::new(env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
                shell.args(["/D", "/S", "/C"]).arg(executable).args(args);
                shell
            } else {
                let mut direct = Command::new(executable);
                direct.args(args);
                direct
            };
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(executable);
        command.args(args);
        command
    }
}

fn resolve_command(command: &str) -> PathBuf {
    let path = PathBuf::from(command);
    if path.components().count() > 1 || path.is_absolute() {
        return path;
    }
    let extensions: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ".com", ""]
    } else {
        &[""]
    };
    let mut directories = env::var_os("PATH")
        .map(|value| env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_default();
    #[cfg(windows)]
    {
        for variable in ["NVM_SYMLINK", "CONDA_PREFIX", "LOCALAPPDATA", "APPDATA"] {
            if let Some(value) = env::var_os(variable) {
                let base = PathBuf::from(value);
                directories.push(base.clone());
                directories.push(base.join("Scripts"));
                directories.push(base.join("npm"));
            }
        }
        directories.push(PathBuf::from(r"C:\Program Files\nodejs"));
        directories.push(PathBuf::from(r"C:\nvm4w\nodejs"));
        if let Some(home) = dirs::home_dir() {
            directories.push(home.join(".local").join("bin"));
        }
    }
    for directory in directories {
        for extension in extensions {
            let candidate = directory.join(format!("{command}{extension}"));
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    path
}

fn test_http(server: &McpServer, sse: bool, tested_at: &str) -> Result<McpTestResult, AppError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    for (key, value) in &server.headers {
        headers.insert(
            HeaderName::from_bytes(key.as_bytes())
                .map_err(|error| AppError::message(error.to_string()))?,
            HeaderValue::from_str(&render_config_value(value, false))
                .map_err(|error| AppError::message(error.to_string()))?,
        );
    }
    let client = Client::builder()
        .timeout(MCP_TIMEOUT)
        .build()
        .map_err(|error| AppError::message(error.to_string()))?;
    let init = client
        .post(&server.url)
        .headers(headers.clone())
        .json(&initialize_request())
        .send()
        .map_err(|error| AppError::message(format!("MCP initialize failed: {error}")))?;
    if !init.status().is_success() {
        let status = init.status();
        let detail = init.text().unwrap_or_default();
        let detail = http_error_detail(&detail);
        let error = if detail.is_empty() {
            format!("Initialize returned HTTP {status}")
        } else {
            format!("Initialize returned HTTP {status}: {detail}")
        };
        return Ok(McpTestResult {
            status: "error".to_string(),
            error,
            output: detail,
            tools: Vec::new(),
            tested_at: tested_at.to_string(),
        });
    }
    let session_id = init
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(session) = session_id {
        headers.insert(
            "mcp-session-id",
            HeaderValue::from_str(&session)
                .map_err(|error| AppError::message(error.to_string()))?,
        );
    }
    let response = client
        .post(&server.url)
        .headers(headers)
        .json(&tools_request())
        .send()
        .map_err(|error| AppError::message(format!("MCP tools/list failed: {error}")))?;
    let body = response
        .text()
        .map_err(|error| AppError::message(error.to_string()))?;
    let value = if sse || body.trim_start().starts_with("event:") || body.contains("\ndata:") {
        body.lines()
            .find_map(|line| line.strip_prefix("data:").map(str::trim))
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .ok_or_else(|| AppError::message("SSE response did not contain JSON data"))?
    } else {
        serde_json::from_str(&body)?
    };
    Ok(success_test(value, tested_at))
}

fn http_error_detail(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        for key in ["error_description", "message", "error"] {
            if let Some(detail) = value.get(key).and_then(Value::as_str) {
                return detail.trim().chars().take(240).collect();
            }
        }
    }
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

fn initialize_request() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"codex-switch","version":env!("CARGO_PKG_VERSION")}}})
}

fn tools_request() -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
}

fn success_test(value: Value, tested_at: &str) -> McpTestResult {
    let tools: Vec<McpTool> = value
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|tool| {
                    Some(McpTool {
                        name: tool.get("name")?.as_str()?.to_string(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        input_schema: tool
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    McpTestResult {
        status: "ok".to_string(),
        error: String::new(),
        output: format!("{} tools", tools.len()),
        tools,
        tested_at: tested_at.to_string(),
    }
}

fn counts_for_mcp(items: &[McpServer], db: &Database) -> Result<CapabilityCounts, AppError> {
    counts(items.iter().map(|item| &item.targets), "mcp", db)
}

fn counts_for_skills(items: &[Skill], db: &Database) -> Result<CapabilityCounts, AppError> {
    counts(items.iter().map(|item| &item.targets), "skill", db)
}

fn counts<'a>(
    targets: impl Iterator<Item = &'a CapabilityTargets>,
    capability_type: &str,
    db: &Database,
) -> Result<CapabilityCounts, AppError> {
    let mut counts = CapabilityCounts {
        codex: 0,
        claude: 0,
        gemini: 0,
        status: "ok".to_string(),
    };
    for target in targets {
        counts.codex += usize::from(target.codex);
        counts.claude += usize::from(target.claude);
        counts.gemini += usize::from(target.gemini);
    }
    for agent in [AGENT_CODEX, AGENT_CLAUDE, AGENT_GEMINI] {
        if let Some((_, status, _)) = db.sync_state(capability_type, agent)? {
            if status == "error" {
                counts.status = "error".to_string();
            }
        }
    }
    Ok(counts)
}

fn hash_value(value: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).unwrap_or_default())
    )
}

fn app_data_dir() -> Result<PathBuf, AppError> {
    Ok(dirs::home_dir()
        .ok_or_else(|| AppError::message("Unable to determine home directory"))?
        .join(APP_HOME_DIR))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    fs::write(&temp, bytes)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(temp, path)?;
    Ok(())
}

fn copy_dir(source: &Path, target: &Path) -> Result<(), AppError> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        if source_path.is_dir() {
            copy_dir(&source_path, &target_path)?;
        } else {
            fs::copy(source_path, target_path)?;
        }
    }
    Ok(())
}

fn remove_dir_all_context(path: &Path, agent: &str) -> Result<(), AppError> {
    fs::remove_dir_all(path).map_err(|error| {
        AppError::message(format!(
            "Failed to remove stale Skill target for {agent}: {} ({error})",
            path.to_string_lossy()
        ))
    })
}

fn unique_trash_path(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    for attempt in 1..1000 {
        let candidate = base.with_file_name(format!(
            "{}-{}",
            base.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("skill"),
            attempt
        ));
        if !candidate.exists() {
            return candidate;
        }
    }
    base.with_file_name(format!(
        "{}-{}",
        base.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("skill"),
        Uuid::new_v4()
    ))
}

fn same_path(left: &Path, right: &Path) -> bool {
    let normalized = |path: &Path| {
        path.canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    normalized(left) == normalized(right)
}

fn sanitize_segment(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

fn now_string() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_renders_skill_markdown() {
        let (name, description, body) = parse_skill_md(
            "---\nname: \"Code Review\"\ndescription: \"Find bugs\"\n---\nCheck behavior.\n",
        )
        .unwrap();
        assert_eq!(name, "Code Review");
        assert_eq!(description, "Find bugs");
        assert_eq!(body, "Check behavior.");
    }

    #[test]
    fn rejects_unsafe_skill_names() {
        assert!(!filesystem_safe_name("bad/name"));
        assert!(!filesystem_safe_name("NUL"));
        assert!(filesystem_safe_name("Code Review"));
    }

    #[test]
    fn hides_system_and_shadow_builtin_skills() {
        assert!(is_hidden_system_skill_path(
            "C:/Users/me/.codex-switcher/skills/.system/imagegen"
        ));
        assert!(is_shadow_builtin_skill(
            Path::new("C:/Users/me/.codex-switcher/skills/imagegen"),
            "imagegen",
        ));
        assert!(!is_shadow_builtin_skill(
            Path::new("C:/Users/me/.codex-switcher/skills/custom-review"),
            "custom-review",
        ));
        assert!(!is_shadow_builtin_skill(
            Path::new("C:/Users/me/.codex-switcher/skills/.system/imagegen"),
            "imagegen",
        ));
    }

    #[test]
    fn codex_skill_root_uses_agents_directory() {
        let root = codex_skill_root();
        assert_eq!(
            root.file_name().and_then(|value| value.to_str()),
            Some("skills")
        );
        assert_eq!(
            root.parent()
                .and_then(Path::file_name)
                .and_then(|value| value.to_str()),
            Some(".agents")
        );
    }

    #[test]
    fn switcher_skill_root_points_to_user_skills() {
        let root = switcher_skill_root();
        assert_eq!(
            root.file_name().and_then(|value| value.to_str()),
            Some("skills")
        );
        assert_eq!(
            root.parent()
                .and_then(Path::file_name)
                .and_then(|value| value.to_str()),
            Some(".codex-switcher")
        );
        assert_eq!(system_skill_root(), root.join(".system"));
    }

    #[test]
    fn writes_skill_config_without_existing_skills_table() {
        let mut doc = "model = \"gpt-5\"\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        write_skill_config_entries(
            &mut doc,
            vec![(
                "C:\\Users\\TT\\.codex-switcher\\skills\\.system\\imagegen\\SKILL.md".to_string(),
                false,
            )],
        );
        let text = doc.to_string();
        assert!(text.contains("[[skills.config]]"));
        assert!(text.contains("enabled = false"));
        assert_eq!(
            read_codex_skill_config_from_text(&text)
                .unwrap()
                .values()
                .next()
                .copied(),
            Some(false)
        );
    }

    #[test]
    fn parses_discovered_http_mcp_server() {
        let server = mcp_from_spec(
            "remote",
            &json!({"httpUrl":"https://example.test/mcp","headers":{"X-Test":"value"}}),
            AGENT_GEMINI,
        )
        .unwrap();
        assert_eq!(server.transport, "http");
        assert_eq!(server.url, "https://example.test/mcp");
        assert!(server.targets.gemini);
    }

    #[test]
    fn renders_secret_header_templates() {
        let value = ConfigValue {
            value: "smithery-key".to_string(),
            secret: true,
            credential_id: String::new(),
            template: "Bearer {value}".to_string(),
        };
        assert_eq!(render_config_value(&value, false), "Bearer smithery-key");
        assert_eq!(render_config_value(&value, true), "Bearer ••••••••");
        let already_prefixed = ConfigValue {
            value: "  Bearer smithery-key  ".to_string(),
            ..value
        };
        assert_eq!(
            render_config_value(&already_prefixed, false),
            "Bearer smithery-key"
        );
    }

    #[test]
    fn extracts_http_error_details() {
        assert_eq!(
            http_error_detail(r#"{"error":"invalid_token","error_description":"Invalid token"}"#),
            "Invalid token"
        );
        assert_eq!(
            http_error_detail("  gateway unavailable \n"),
            "gateway unavailable"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn stdio_test_starts_server_and_lists_tools() {
        let server = McpServer {
            id: String::new(),
            target_key: String::new(),
            name: "local-test".to_string(),
            description: String::new(),
            transport: "stdio".to_string(),
            command: "powershell.exe".to_string(),
            args: vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                r#"Write-Output '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping","description":"Ping tool","inputSchema":{}}]}}'"#.to_string(),
            ],
            working_directory: String::new(),
            url: String::new(),
            env: BTreeMap::new(),
            headers: BTreeMap::new(),
            targets: CapabilityTargets::default(),
            last_test_status: String::new(),
            last_test_error: String::new(),
            last_test_at: String::new(),
            cached_tools: Vec::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let result = test_stdio(&server, "now").unwrap();
        assert_eq!(result.status, "ok");
        assert_eq!(result.tools.len(), 1);
        assert_eq!(result.tools[0].name, "ping");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn command_resolution_prefers_windows_launchers_over_extensionless_shims() {
        let resolved = resolve_command("npx");
        assert_ne!(
            resolved.extension().and_then(|value| value.to_str()),
            None,
            "npx should resolve to an executable Windows launcher, got {}",
            resolved.display()
        );
    }
}
