//! Agent Skills discovery and system-prompt formatting.
//!
//! Skills are Markdown files with YAML frontmatter. They are discovered from
//! the user configuration directory, the current project's `.hallucinate`
//! directory, the shared `.agents` protocol locations, and optional paths
//! passed on the command line.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{config, error::AgentError};

const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// A loaded skill that can be advertised to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Machine-readable skill name.
    pub name: String,

    /// Brief explanation of when to use the skill.
    pub description: String,

    /// Absolute path to the Markdown file.
    pub file_path: PathBuf,

    /// Directory against which paths in the skill are resolved.
    pub base_dir: PathBuf,

    /// Whether the skill may only be invoked explicitly.
    pub disable_model_invocation: bool,
}

/// A non-fatal problem encountered while loading a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiagnostic {
    /// Human-readable diagnostic message.
    pub message: String,

    /// Path to the skill file that caused the diagnostic.
    pub path: PathBuf,
}

/// The result of skill discovery.
#[derive(Debug, Default)]
pub struct SkillLoadResult {
    /// Successfully loaded skills.
    pub skills: Vec<Skill>,

    /// Non-fatal problems encountered during loading.
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Options controlling skill discovery.
#[derive(Debug, Clone)]
pub struct SkillLoadOptions {
    /// Working directory whose project-local skills should be loaded.
    pub cwd: PathBuf,

    /// Extra skill files or directories, normally from `--skill`.
    pub skill_paths: Vec<PathBuf>,

    /// Whether to load the standard user and project skill directories,
    /// including the shared `.agents` locations.
    pub include_defaults: bool,

    /// Whether automatic discovery includes user-level skill directories.
    /// Explicit `skill_paths` are loaded independently of this setting.
    pub include_global: bool,

    /// A list of skill IDs to only enable.
    pub skill_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    /// Machine-readable skill name.
    name: Option<String>,

    /// Brief explanation of when to use the skill.
    description: Option<String>,

    /// Whether the skill may only be invoked explicitly.
    #[serde(rename = "disable-model-invocation", default)]
    disable_model_invocation: bool,
}

/// Load skills from the configured default locations and explicit paths.
pub fn load_skills(options: &SkillLoadOptions) -> SkillLoadResult {
    load_skills_with_global_dirs(options, config::skills_dir(), config::agents_skills_dir())
}

fn load_skills_with_global_dirs(
    options: &SkillLoadOptions,
    global_skills_dir: Option<PathBuf>,
    global_agents_skills_dir: Option<PathBuf>,
) -> SkillLoadResult {
    let mut result = SkillLoadResult::default();
    let mut seen_paths = HashSet::new();
    let mut seen_names = HashSet::new();

    if options.include_defaults {
        // Preserve the existing built-in locations first. This keeps the
        // traditional first-loaded-skill-wins merge behavior when a skill is
        // present in more than one location.
        if options.include_global
            && let Some(directory) = &global_skills_dir
        {
            load_skills_from_dir(
                &directory,
                &options.skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        }

        load_skills_from_dir(
            &config::project_skills_dir(&options.cwd),
            &options.skill_ids,
            &mut result,
            &mut seen_paths,
            &mut seen_names,
        );

        // `.agents/skills` is a shared convention used by multiple agent
        // harnesses. Unlike the built-in locations, root Markdown files in
        // these directories are not skills; skills are declared by SKILL.md
        // files or Markdown files below a grouping directory.
        if options.include_global
            && let Some(directory) = &global_agents_skills_dir
        {
            load_skills_from_dir_with_root_files(
                &directory,
                false,
                &options.skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        }

        for directory in project_agents_skills_dirs(&options.cwd) {
            // Ancestor discovery can reach the user's shared global directory.
            if !options.include_global
                && global_agents_skills_dir.as_ref().is_some_and(|global| {
                    directory
                        .canonicalize()
                        .unwrap_or_else(|_| directory.clone())
                        == global.canonicalize().unwrap_or_else(|_| global.clone())
                })
            {
                continue;
            }

            load_skills_from_dir_with_root_files(
                &directory,
                false,
                &options.skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        }
    }

    for path in &options.skill_paths {
        let path = expand_path(path, &options.cwd);

        if path.is_dir() {
            load_skills_from_dir(
                &path,
                &options.skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        } else if path.is_file() && is_markdown_file(&path) {
            load_skill_file(
                &path,
                &options.skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        } else {
            result.diagnostics.push(SkillDiagnostic {
                message: if path.exists() {
                    "skill path must be a Markdown file or directory".to_string()
                } else {
                    "skill path does not exist".to_string()
                },
                path,
            });
        }
    }

    result
}

/// Expand an explicitly invoked `/skill:name` command.
///
/// Unknown skills are returned unchanged so slash commands owned by a
/// provider remain usable. Explicit invocation includes the complete skill
/// body and appends any arguments after it.
pub fn expand_skill_command(
    text: &str,
    skills: &[Skill],
) -> Result<String, AgentError> {
    let input = text.trim_start();

    let Some(command) = input.strip_prefix("/skill:") else {
        return Ok(text.to_string());
    };

    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    let name = &command[..end];

    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        return Ok(text.to_string());
    };

    let block = read_skill_block(skill)?;
    let arguments = command[end..].trim();

    Ok(if arguments.is_empty() {
        block
    } else {
        format!("{block}\n\n{arguments}")
    })
}

/// Append fresh skill instructions to `text` in the supplied order.
///
/// Returns the first read error without producing a partial message. With no
/// skills, the text is returned unchanged.
pub fn append_skill_blocks(
    text: &str,
    skills: &[Skill],
) -> Result<String, AgentError> {
    let blocks = skills
        .iter()
        .map(read_skill_block)
        .collect::<Result<Vec<_>, _>>()?;

    if blocks.is_empty() {
        return Ok(text.to_string());
    }

    Ok(format!("{text}\n\n{}", blocks.join("\n\n")))
}

fn read_skill_block(skill: &Skill) -> Result<String, AgentError> {
    let content = fs::read_to_string(&skill.file_path)
        .map_err(|error| AgentError::FailedToReadSkill(skill.name.clone(), error))?;

    let body = skill_body(&content).trim();

    Ok(format!(
        "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
        escape_xml(&skill.name),
        escape_xml(&skill.file_path.to_string_lossy()),
        escape_xml(&skill.base_dir.to_string_lossy()),
        body
    ))
}

/// Format model-invocable skills according to the Agent Skills convention.
pub fn format_skills_for_prompt(skills: &[Skill]) -> String {
    let visible: Vec<_> = skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .collect();

    if visible.is_empty() {
        return String::new();
    }

    let mut output = String::from(
        "\n\nThe following skills provide specialized instructions for specific tasks.\n\
Use the read tool to load a skill's file when the task matches its description.\n\
When a skill file references a relative path, resolve it against the skill directory \
(parent of SKILL.md) and use that absolute path in tool commands.\n\n<available_skills>",
    );

    for skill in visible {
        output.push_str("\n  <skill>\n");
        output.push_str(&format!("    <name>{}</name>\n", escape_xml(&skill.name)));
        output.push_str(&format!(
            "    <description>{}</description>\n",
            escape_xml(&skill.description)
        ));
        output.push_str(&format!(
            "    <location>{}</location>\n",
            escape_xml(&skill.file_path.to_string_lossy())
        ));
        output.push_str("  </skill>");
    }
    output.push_str("\n</available_skills>");

    output
}

/// Recursively load skills from a directory, treating root files as skills.
fn load_skills_from_dir(
    directory: &Path,
    skill_ids: &[String],
    result: &mut SkillLoadResult,
    seen_paths: &mut HashSet<PathBuf>,
    seen_names: &mut HashSet<String>,
) {
    load_skills_from_dir_with_root_files(
        directory, true, skill_ids, result, seen_paths, seen_names,
    );
}

/// Recursively load skills from a directory, with optional root file handling.
fn load_skills_from_dir_with_root_files(
    directory: &Path,
    include_root_files: bool,
    skill_ids: &[String],
    result: &mut SkillLoadResult,
    seen_paths: &mut HashSet<PathBuf>,
    seen_names: &mut HashSet<String>,
) {
    if !directory.is_dir() {
        return;
    }

    // A directory containing SKILL.md is itself a skill and is not a container.
    let root_skill = directory.join("SKILL.md");
    if root_skill.is_file() {
        load_skill_file(&root_skill, skill_ids, result, seen_paths, seen_names);
        return;
    }

    let Ok(entries) = fs::read_dir(directory) else {
        result.diagnostics.push(SkillDiagnostic {
            message: "failed to read skills directory".to_string(),
            path: directory.to_path_buf(),
        });
        return;
    };

    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();

        if name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target") {
            continue;
        }

        if path.is_dir() {
            // Root files are special only for the directory supplied by the
            // caller. Markdown files inside grouping directories are valid
            // `.agents` skills.
            load_skills_from_dir_with_root_files(
                &path, true, skill_ids, result, seen_paths, seen_names,
            );
        } else if include_root_files && is_markdown_file(&path) {
            load_skill_file(&path, skill_ids, result, seen_paths, seen_names);
        }
    }
}

/// Load a single skill Markdown file and add it to the result.
fn load_skill_file(
    path: &Path,
    skill_ids: &[String],
    result: &mut SkillLoadResult,
    seen_paths: &mut HashSet<PathBuf>,
    seen_names: &mut HashSet<String>,
) {
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !seen_paths.insert(canonical_path) {
        return;
    }

    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) => {
            result.diagnostics.push(SkillDiagnostic {
                message: format!("failed to read skill: {error}"),
                path: path.to_path_buf(),
            });

            return;
        },
    };

    let frontmatter = match parse_frontmatter(&content) {
        Ok(frontmatter) => frontmatter,
        Err(message) => {
            if path.file_name().is_some_and(|name| name == "SKILL.md") {
                result.diagnostics.push(SkillDiagnostic {
                    message,
                    path: path.to_path_buf(),
                });
            }

            return;
        },
    };

    let Some(description) = frontmatter
        .description
        .filter(|value| !value.trim().is_empty())
    else {
        result.diagnostics.push(SkillDiagnostic {
            message: "description is required".to_string(),
            path: path.to_path_buf(),
        });

        return;
    };

    let fallback_name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();

    let name = frontmatter.name.unwrap_or(fallback_name);

    if skill_ids.len() > 0 && !skill_ids.contains(&name) {
        return;
    }

    for message in validate_skill(&name, &description) {
        result.diagnostics.push(SkillDiagnostic {
            message,
            path: path.to_path_buf(),
        });
    }

    if !seen_names.insert(name.clone()) {
        result.diagnostics.push(SkillDiagnostic {
            message: format!("skill name collision: {name:?}; keeping the first skill"),
            path: path.to_path_buf(),
        });

        return;
    }

    result.skills.push(Skill {
        name,
        description,
        file_path: path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
        base_dir: path.parent().unwrap_or(Path::new(".")).to_path_buf(),
        disable_model_invocation: frontmatter.disable_model_invocation,
    });
}

/// Parse YAML frontmatter from a skill Markdown file.
fn parse_frontmatter(content: &str) -> Result<SkillFrontmatter, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);

    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        return Err("skill is missing YAML frontmatter".to_string());
    };

    let Some(end) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) else {
        return Err("skill frontmatter is not terminated".to_string());
    };

    serde_yaml::from_str(&rest[..end])
        .map_err(|error| format!("invalid skill frontmatter: {error}"))
}

/// Extract the skill body (content after YAML frontmatter).
fn skill_body(content: &str) -> &str {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);

    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        return content;
    };

    let Some(end) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) else {
        return content;
    };

    let body_start = end
        + if rest[end..].starts_with("\n---\r\n") {
            6
        } else {
            5
        };

    &rest[body_start..]
}

/// Validate a skill's name and description, returning any validation errors.
fn validate_skill(
    name: &str,
    description: &str,
) -> Vec<String> {
    let mut messages = Vec::new();

    if name.len() > MAX_NAME_LENGTH {
        messages.push(format!("name exceeds {MAX_NAME_LENGTH} characters"));
    }

    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
    {
        messages.push(
            "name must use lowercase letters, numbers, and single internal hyphens".to_string(),
        );
    }

    if description.len() > MAX_DESCRIPTION_LENGTH {
        messages.push(format!(
            "description exceeds {MAX_DESCRIPTION_LENGTH} characters"
        ));
    }

    messages
}

/// Check whether a path has a Markdown file extension.
fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// Collect `.agents/skills` directories from cwd up to the git root.
fn project_agents_skills_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let mut directory = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());

    let git_root = find_git_root(&directory);

    loop {
        directories.push(config::project_agents_skills_dir(&directory));

        if git_root.as_ref().is_some_and(|root| root == &directory) {
            break;
        }

        let Some(parent) = directory.parent() else {
            break;
        };

        if parent == directory {
            break;
        }

        directory = parent.to_path_buf();
    }

    directories
}

/// Find the git root directory starting from the given path.
fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut directory = start.to_path_buf();

    loop {
        if directory.join(".git").exists() {
            return Some(directory);
        }

        let parent = directory.parent()?.to_path_buf();
        if parent == directory {
            return None;
        }

        directory = parent;
    }
}

/// Expand a path by resolving tilde and joining relative paths to cwd.
fn expand_path(
    path: &Path,
    cwd: &Path,
) -> PathBuf {
    let path = path.to_string_lossy();
    let expanded = shellexpand::tilde(&path);
    let path = PathBuf::from(expanded.as_ref());

    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Escape XML special characters in a string.
fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a temporary directory with a unique name for skill tests.
    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hallucinate-skills-{name}-{}",
            uuid::Uuid::new_v4()
        ));

        fs::create_dir_all(&path).unwrap();

        path
    }

    /// Write a skill file to disk, creating parent directories as needed.
    fn write_skill(
        path: &Path,
        content: &str,
    ) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn excludes_global_skills_but_keeps_project_and_explicit_skills() {
        let root = temp_dir("global-filter");
        let cwd = root.join("project");
        let global = root.join("global-skills");
        let global_agents = root.join(".agents/skills");

        fs::create_dir_all(&cwd).unwrap();

        for (path, name) in [
            (global.join("shared/SKILL.md"), "shared"),
            (global_agents.join("global-agent/SKILL.md"), "global-agent"),
            (cwd.join(".hallucinate/skills/shared/SKILL.md"), "shared"),
            (
                cwd.join(".agents/skills/project-agent/SKILL.md"),
                "project-agent",
            ),
            (root.join("explicit/SKILL.md"), "explicit"),
        ] {
            write_skill(
                &path,
                &format!("---\nname: {name}\ndescription: {name}\n---\n"),
            );
        }

        let mut options = SkillLoadOptions {
            cwd: cwd.clone(),
            skill_paths: vec![root.join("explicit")],
            include_defaults: true,
            include_global: false,
            skill_ids: Vec::new(),
        };

        let excluded = load_skills_with_global_dirs(
            &options,
            Some(global.clone()),
            Some(global_agents.clone()),
        );

        assert_eq!(excluded.skills.len(), 3);
        assert!(excluded.skills.iter().any(|skill| skill.name == "shared"
            && skill.file_path.starts_with(cwd.canonicalize().unwrap())));
        assert!(
            excluded
                .skills
                .iter()
                .any(|skill| skill.name == "project-agent")
        );
        assert!(excluded.skills.iter().any(|skill| skill.name == "explicit"));
        assert!(excluded.diagnostics.is_empty());

        options.include_global = true;
        let included =
            load_skills_with_global_dirs(&options, Some(global.clone()), Some(global_agents));

        assert_eq!(included.skills.len(), 4);
        assert!(
            included
                .skills
                .iter()
                .any(|skill| skill.name == "global-agent")
        );
        assert!(included.skills.iter().any(|skill| skill.name == "shared"
            && skill.file_path.starts_with(global.canonicalize().unwrap())));
        assert!(
            included
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("collision"))
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loads_nested_skill_directories() {
        let directory = temp_dir("nested");

        write_skill(
            &directory.join("git/SKILL.md"),
            "---\nname: git-helper\ndescription: Help with Git tasks\n---\n# Git",
        );

        let result = load_skills(&SkillLoadOptions {
            cwd: directory.clone(),
            skill_paths: vec![directory.clone()],
            include_defaults: false,
            include_global: true,
            skill_ids: Vec::new(),
        });

        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].name, "git-helper");
        assert_eq!(result.skills[0].base_dir, directory.join("git"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn skill_root_is_preferred_to_nested_skills() {
        let directory = temp_dir("root");

        write_skill(
            &directory.join("SKILL.md"),
            "---\ndescription: Root skill\n---\n",
        );

        write_skill(
            &directory.join("child/SKILL.md"),
            "---\ndescription: Child skill\n---\n",
        );

        let result = load_skills(&SkillLoadOptions {
            cwd: directory.clone(),
            skill_paths: vec![directory.clone()],
            include_defaults: false,
            include_global: true,
            skill_ids: Vec::new(),
        });

        assert_eq!(result.skills.len(), 1);

        assert_eq!(
            result.skills[0].name,
            directory.file_name().unwrap().to_string_lossy()
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loads_agents_skills_and_ignores_root_markdown() {
        let directory = temp_dir("agents");
        let available_skill_ids: Vec<String> = Vec::new();

        write_skill(
            &directory.join("root-file.md"),
            "---\nname: root-file\ndescription: Root file\n---\n",
        );

        write_skill(
            &directory.join("group/nested.md"),
            "---\nname: nested\ndescription: Nested skill\n---\n",
        );

        write_skill(
            &directory.join("declared/SKILL.md"),
            "---\nname: declared\ndescription: Declared skill\n---\n",
        );

        let mut result = SkillLoadResult::default();
        let mut seen_paths = HashSet::new();
        let mut seen_names = HashSet::new();

        load_skills_from_dir_with_root_files(
            &directory,
            false,
            &available_skill_ids,
            &mut result,
            &mut seen_paths,
            &mut seen_names,
        );

        assert_eq!(
            result
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["declared", "nested"]
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loads_project_agents_directories_from_cwd_to_repo_root() {
        let directory = temp_dir("agents-ancestors");
        let cwd = directory.join("packages").join("feature");
        let available_skill_ids: Vec<String> = Vec::new();

        fs::create_dir_all(&cwd).unwrap();

        fs::create_dir(directory.join(".git")).unwrap();
        write_skill(
            &directory.join(".agents/skills/repo/SKILL.md"),
            "---\nname: repo\ndescription: Repository skill\n---\n",
        );

        write_skill(
            &directory.join("packages/.agents/skills/package/SKILL.md"),
            "---\nname: package\ndescription: Package skill\n---\n",
        );

        let directories = project_agents_skills_dirs(&cwd);
        let canonical_cwd = cwd.canonicalize().unwrap();
        let canonical_root = directory.canonicalize().unwrap();

        assert_eq!(directories[0], canonical_cwd.join(".agents/skills"));
        assert!(directories.contains(&canonical_root.join(".agents/skills")));

        let mut result = SkillLoadResult::default();
        let mut seen_paths = HashSet::new();
        let mut seen_names = HashSet::new();

        for skill_directory in directories {
            load_skills_from_dir_with_root_files(
                &skill_directory,
                false,
                &available_skill_ids,
                &mut result,
                &mut seen_paths,
                &mut seen_names,
            );
        }

        assert_eq!(result.skills.len(), 2);
        assert!(result.skills.iter().any(|skill| skill.name == "package"));
        assert!(result.skills.iter().any(|skill| skill.name == "repo"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_missing_description() {
        let directory = temp_dir("description");

        write_skill(&directory.join("bad/SKILL.md"), "---\nname: bad\n---\n");

        let result = load_skills(&SkillLoadOptions {
            cwd: directory.clone(),
            skill_paths: vec![directory.clone()],
            include_defaults: false,
            include_global: true,
            skill_ids: Vec::new(),
        });

        assert!(result.skills.is_empty());
        assert!(result.diagnostics[0].message.contains("description"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn deduplicates_skills_merged_from_multiple_directories() {
        let directory = temp_dir("dedupe");
        let first = directory.join("first");
        let second = directory.join("second");

        write_skill(
            &first.join("shared/SKILL.md"),
            "---\nname: shared\ndescription: First skill\n---\n",
        );
        write_skill(
            &second.join("shared/SKILL.md"),
            "---\nname: shared\ndescription: Second skill\n---\n",
        );

        let result = load_skills(&SkillLoadOptions {
            cwd: directory.clone(),
            skill_paths: vec![first.clone(), second],
            include_defaults: false,
            include_global: true,
            skill_ids: Vec::new(),
        });

        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].description, "First skill");
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("skill name collision"))
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn expands_explicit_skill_commands_with_arguments() {
        let directory = temp_dir("expand");
        let path = directory.join("review/SKILL.md");

        write_skill(
            &path,
            "---\nname: review\ndescription: Review code\n---\nCheck the diff",
        );

        let result = load_skills(&SkillLoadOptions {
            cwd: directory.clone(),
            skill_paths: vec![directory.clone()],
            include_defaults: false,
            include_global: true,
            skill_ids: Vec::new(),
        });

        let expanded = expand_skill_command("/skill:review be strict", &result.skills).unwrap();

        assert!(expanded.contains("<skill name=\"review\""));
        assert!(expanded.contains("Check the diff"));
        assert!(expanded.ends_with("be strict"));
        assert_eq!(
            expand_skill_command("/skill:missing", &result.skills).unwrap(),
            "/skill:missing"
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn appends_exact_skill_blocks_in_order_using_current_file_contents() {
        let directory = temp_dir("attach");

        let first = Skill {
            name: "first".into(),
            description: "First skill".into(),
            file_path: directory.join("one&two.md"),
            base_dir: PathBuf::from("/tmp/<example>"),
            disable_model_invocation: true,
        };
        let second = Skill {
            name: "second".into(),
            file_path: directory.join("other.md"),
            ..first.clone()
        };

        write_skill(&first.file_path, "---\nname: ignored\n---\n Body & text \n");
        write_skill(&second.file_path, "Other body");

        let prompt = "  keep whitespace \n";
        let first_block = format!(
            "<skill name=\"first\" location=\"{}/one&amp;two.md\">\nReferences are relative to /tmp/&lt;example&gt;.\n\nBody & text\n</skill>",
            directory.display(),
        );
        let second_block = format!(
            "<skill name=\"second\" location=\"{}/other.md\">\nReferences are relative to /tmp/&lt;example&gt;.\n\nOther body\n</skill>",
            directory.display(),
        );

        assert_eq!(append_skill_blocks(prompt, &[]).unwrap(), prompt);
        assert_eq!(
            append_skill_blocks(prompt, std::slice::from_ref(&first)).unwrap(),
            format!("{prompt}\n\n{first_block}")
        );
        assert_eq!(
            expand_skill_command("  /skill:first   add this  ", std::slice::from_ref(&first))
                .unwrap(),
            format!("{first_block}\n\nadd this")
        );

        let skills = [second, first];
        assert_eq!(
            append_skill_blocks(prompt, &skills).unwrap(),
            format!("{prompt}\n\n{second_block}\n\n{first_block}")
        );

        write_skill(&skills[1].file_path, "Updated body");
        assert!(
            append_skill_blocks(prompt, &skills)
                .unwrap()
                .ends_with("Updated body\n</skill>")
        );

        fs::remove_file(&skills[1].file_path).unwrap();
        assert!(
            matches!(append_skill_blocks(prompt, &skills), Err(AgentError::FailedToReadSkill(name, error)) if name == "first" && error.kind() == std::io::ErrorKind::NotFound)
        );

        fs::write(&skills[1].file_path, [0xff]).unwrap();
        assert!(
            matches!(append_skill_blocks(prompt, &skills), Err(AgentError::FailedToReadSkill(name, error)) if name == "first" && error.kind() == std::io::ErrorKind::InvalidData)
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn formats_only_model_invocable_skills_and_escapes_xml() {
        let skills = vec![
            Skill {
                name: "normal".to_string(),
                description: "Use <this> & that".to_string(),
                file_path: PathBuf::from("/tmp/normal/SKILL.md"),
                base_dir: PathBuf::from("/tmp/normal"),
                disable_model_invocation: false,
            },
            Skill {
                name: "manual".to_string(),
                description: "Manual only".to_string(),
                file_path: PathBuf::from("/tmp/manual/SKILL.md"),
                base_dir: PathBuf::from("/tmp/manual"),
                disable_model_invocation: true,
            },
        ];

        let prompt = format_skills_for_prompt(&skills);

        assert!(prompt.contains("normal"));
        assert!(prompt.contains("Use &lt;this&gt; &amp; that"));
        assert!(!prompt.contains("manual"));
    }
}
