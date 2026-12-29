use rust_embed::Embed;
use serde_json::json;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;

use crate::color;

struct SkillInfo {
    name: String,
    description: String,
    /// `None` when the skill is served from the copy compiled into the binary.
    dir: Option<PathBuf>,
    content: String,
    /// Supplementary files as `(relative path, content)`, sorted by path.
    files: Vec<(String, String)>,
    /// When true, the skill is omitted from `skills list` and `skills get --all`
    /// but can still be fetched by name via `skills get <name>`. Used for
    /// bootstrap stubs that exist for external tooling (e.g. `npx skills add`)
    /// but aren't the intended entry point for agents already inside the CLI.
    hidden: bool,
}

/// Skill content is split across two directories:
///
/// - `skills/` — discovery stubs (picked up by `npx skills add`). Carry
///   `hidden: true` so they don't show up in `skills list` or `skills get
///   --all` inside the CLI, since they exist only to redirect external
///   agents to `skills get core`.
/// - `skill-data/` — runtime skill content served by the CLI (`core`,
///   `electron`, `slack`, `dogfood`, etc.).
///
/// Both are shipped in the npm package and searched by `discover_skills`.
const SKILL_DIRS: &[&str] = &["skills", "skill-data"];

const SUPPLEMENTARY_DIRS: &[&str] = &["references", "templates"];

/// `skill-data/` compiled into the binary, so standalone release binaries can
/// serve version-matched skills without any files on disk. Builds without the
/// directory (for example from the crates.io package) embed nothing.
#[derive(Embed)]
#[folder = "../skill-data/"]
#[allow_missing = true]
struct EmbeddedSkillData;

/// Skills on disk take precedence so `AGENT_BROWSER_SKILLS_DIR`, package
/// installs, and `~/.agent-browser` keep working; the embedded copy is the
/// fallback.
enum SkillSource {
    Dirs(Vec<PathBuf>),
    Embedded,
}

impl SkillSource {
    fn find() -> Option<Self> {
        let dirs = find_skills_dirs();
        if !dirs.is_empty() {
            Some(Self::Dirs(dirs))
        } else if EmbeddedSkillData::iter().next().is_some() {
            Some(Self::Embedded)
        } else {
            None
        }
    }

    fn skills(&self) -> Vec<SkillInfo> {
        match self {
            Self::Dirs(dirs) => discover_skills(dirs),
            Self::Embedded => discover_embedded_skills(),
        }
    }
}

/// Locate the package root that contains the skill directories.
///
/// Resolution order:
/// 1. AGENT_BROWSER_SKILLS_DIR env var (points directly at a single directory)
/// 2. ../  relative to the executable (npm installs: binary is in bin/)
/// 3. Walk up from the executable to find a project root with skill-data/core/SKILL.md
///    (dev builds where binary is in target/debug/ or target/release/)
fn find_package_root() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        if let Some(parent) = exe.parent() {
            // npm install layout: bin/agent-browser-* -> ../
            let candidate = parent.join("..");
            if candidate.join("skill-data/core/SKILL.md").is_file() {
                return Some(candidate.canonicalize().unwrap_or(candidate));
            }

            // dev build layout: walk up from target/debug/ or target/release/
            let mut dir = parent;
            loop {
                if dir.join("skill-data/core/SKILL.md").is_file() {
                    return Some(dir.to_path_buf());
                }
                match dir.parent() {
                    Some(p) => dir = p,
                    None => break,
                }
            }
        }
    }

    None
}

/// Collect skill directories, falling back to `~/.agent-browser` when package discovery fails.
fn find_skills_dirs() -> Vec<PathBuf> {
    // Env var override: single directory, used as-is
    if let Ok(dir) = env::var("AGENT_BROWSER_SKILLS_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return vec![p];
        }
    }

    let Some(root) = find_package_root()
        .or_else(|| std::env::home_dir().map(|home| home.join(".agent-browser")))
    else {
        return vec![];
    };

    SKILL_DIRS
        .iter()
        .map(|d| root.join(d))
        .filter(|p| p.is_dir())
        .collect()
}

/// Parse YAML frontmatter from a SKILL.md file. Returns (name, description, hidden).
fn parse_frontmatter(content: &str) -> Option<(String, String, bool)> {
    let content = content.trim_start();
    if !content.starts_with("---") {
        return None;
    }
    let after_opening = &content[3..];
    let end = after_opening.find("\n---")?;
    let frontmatter = &after_opening[..end];

    let mut name = None;
    let mut description = None;
    let mut hidden = false;

    let lines: Vec<&str> = frontmatter.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(val) = line.strip_prefix("name:") {
            name = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("description:") {
            let mut desc = val.trim().to_string();
            // Consume YAML continuation lines (indented with spaces or tab)
            while i + 1 < lines.len()
                && (lines[i + 1].starts_with("  ") || lines[i + 1].starts_with('\t'))
            {
                i += 1;
                desc.push(' ');
                desc.push_str(lines[i].trim());
            }
            description = Some(desc);
        } else if let Some(val) = line.strip_prefix("hidden:") {
            hidden = matches!(val.trim(), "true" | "yes");
        }
        i += 1;
    }

    Some((name?, description.unwrap_or_default(), hidden))
}

fn skill_not_found(name: &str) -> String {
    format!(
        "Skill not found: {}. Run `agent-browser skills list` to see available skills.",
        name
    )
}

/// Discover all skills across the given directories.
fn discover_skills(dirs: &[PathBuf]) -> Vec<SkillInfo> {
    let mut skills = Vec::new();

    for skills_dir in dirs {
        let entries = match fs::read_dir(skills_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.exists() {
                continue;
            }
            let content = match fs::read_to_string(&skill_md) {
                Ok(c) => c,
                Err(_) => continue,
            };
            if let Some((name, description, hidden)) = parse_frontmatter(&content) {
                skills.push(SkillInfo {
                    name,
                    description,
                    files: collect_supplementary_files(&path),
                    dir: Some(path),
                    content,
                    hidden,
                });
            }
        }
    }

    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// Discover skills compiled into the binary, mirroring `discover_skills`.
fn discover_embedded_skills() -> Vec<SkillInfo> {
    let embedded: Vec<(String, String)> = EmbeddedSkillData::iter()
        .filter_map(|path| {
            let data = EmbeddedSkillData::get(&path)?.data.into_owned();
            Some((path.into_owned(), String::from_utf8(data).ok()?))
        })
        .collect();

    let mut skills: Vec<SkillInfo> = embedded
        .iter()
        .filter_map(|(path, content)| {
            let skill_dir = path
                .strip_suffix("/SKILL.md")
                .filter(|dir| !dir.contains('/'))?;
            let (name, description, hidden) = parse_frontmatter(content)?;
            let mut files: Vec<(String, String)> = embedded
                .iter()
                .filter_map(|(path, content)| {
                    let rel = path.strip_prefix(skill_dir)?.strip_prefix('/')?;
                    let (subdir, file_name) = rel.split_once('/')?;
                    (SUPPLEMENTARY_DIRS.contains(&subdir) && !file_name.contains('/'))
                        .then(|| (rel.to_string(), content.clone()))
                })
                .collect();
            files.sort_by(|a, b| a.0.cmp(&b.0));
            Some(SkillInfo {
                name,
                description,
                dir: None,
                content: content.clone(),
                files,
                hidden,
            })
        })
        .collect();

    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn truncate_description(desc: &str, max_len: usize) -> String {
    if desc.len() <= max_len {
        return desc.to_string();
    }
    let boundary = desc
        .char_indices()
        .take_while(|(i, _)| *i <= max_len)
        .last()
        .map(|(i, _)| i)
        .unwrap_or(max_len);
    let end = desc[..boundary].rfind(' ').unwrap_or(boundary);
    format!("{}...", &desc[..end])
}

/// Collect all supplementary files (references/, templates/) for a skill.
fn collect_supplementary_files(skill_dir: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for subdir_name in SUPPLEMENTARY_DIRS {
        let subdir = skill_dir.join(subdir_name);
        if !subdir.is_dir() {
            continue;
        }
        let mut entries: Vec<_> = match fs::read_dir(&subdir) {
            Ok(e) => e.flatten().collect(),
            Err(_) => continue,
        };
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_file() {
                if let Ok(content) = fs::read_to_string(&path) {
                    let rel = format!(
                        "{}/{}",
                        subdir_name,
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    files.push((rel, content));
                }
            }
        }
    }
    files
}

/// Resolve a `--ref` value against a skill's supplementary files. Accepts the
/// relative path (`references/commands.md`), the file name (`commands.md`), or
/// the file stem (`commands`). Matching only against collected files keeps the
/// lookup inside the skill directory.
fn resolve_ref<'a>(
    files: &'a [(String, String)],
    wanted: &str,
) -> Result<&'a (String, String), String> {
    let wanted = wanted.trim_start_matches("./");
    let matches: Vec<&(String, String)> = files
        .iter()
        .filter(|(path, _)| {
            let file_name = path.rsplit('/').next().unwrap_or(path);
            let stem = file_name.split('.').next().unwrap_or(file_name);
            path == wanted || file_name == wanted || stem == wanted
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("Reference not found: {}", wanted)),
        many => Err(format!(
            "Ambiguous reference {}: matches {}",
            wanted,
            many.iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn print_error(json_mode: bool, message: &str) {
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&json!({ "success": false, "error": message }))
                .unwrap_or_default()
        );
    } else {
        eprintln!("{} {}", color::error_indicator(), message);
    }
}

fn run_get_refs(skill: &SkillInfo, refs: &[String], json_mode: bool) {
    let files = &skill.files;
    let mut selected = Vec::new();
    for wanted in refs {
        match resolve_ref(files, wanted) {
            Ok(file) => {
                if !selected.contains(&file) {
                    selected.push(file);
                }
            }
            Err(message) => {
                let available = if files.is_empty() {
                    format!("{} has no references", skill.name)
                } else {
                    format!(
                        "Available: {}",
                        files
                            .iter()
                            .map(|(path, _)| path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                print_error(json_mode, &format!("{}. {}", message, available));
                exit(1);
            }
        }
    }

    if json_mode {
        let files: Vec<serde_json::Value> = selected
            .iter()
            .map(|(path, content)| json!({ "path": path, "content": content }))
            .collect();
        println!(
            "{}",
            serde_json::to_string(&json!({
                "success": true,
                "data": [{ "name": skill.name, "files": files }],
            }))
            .unwrap_or_default()
        );
    } else {
        for (i, (path, content)) in selected.iter().enumerate() {
            if selected.len() > 1 {
                if i > 0 {
                    println!();
                }
                println!("--- {} ---\n", path);
            }
            print!("{}", content);
            if !content.ends_with('\n') {
                println!();
            }
        }
    }
}

fn run_list(source: &SkillSource, json_mode: bool) {
    let skills: Vec<SkillInfo> = source.skills().into_iter().filter(|s| !s.hidden).collect();
    if skills.is_empty() {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string(&json!({ "success": true, "data": [] })).unwrap_or_default()
            );
        } else {
            println!("No skills found");
        }
        return;
    }

    if json_mode {
        let items: Vec<serde_json::Value> = skills
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&json!({ "success": true, "data": items })).unwrap_or_default()
        );
    } else {
        let max_name = skills.iter().map(|s| s.name.len()).max().unwrap_or(0);
        for s in &skills {
            println!(
                "  {:<width$}  {}",
                s.name,
                truncate_description(&s.description, 70),
                width = max_name
            );
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct GetArgs {
    names: Vec<String>,
    refs: Vec<String>,
    ignored: Vec<String>,
    full: bool,
    all: bool,
}

/// Parses `skills get` operands. Everything after `--` is a skill name.
fn parse_get_args(operands: &[String]) -> Result<GetArgs, &'static str> {
    let mut parsed = GetArgs::default();
    let mut rest = operands.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--" => {
                parsed.names.extend(rest.by_ref().cloned());
                break;
            }
            "--full" => parsed.full = true,
            "--all" => parsed.all = true,
            "--ref" => {
                match rest.next() {
                    Some(value) => parsed.refs.push(value.clone()),
                    None => return Err(
                        "--ref needs a value. Usage: agent-browser skills get <name> --ref <ref>",
                    ),
                }
            }
            other => match other.strip_prefix("--ref=") {
                Some(value) => parsed.refs.push(value.to_string()),
                None if other.starts_with('-') => parsed.ignored.push(arg.clone()),
                None => parsed.names.push(arg.clone()),
            },
        }
    }
    Ok(parsed)
}

fn run_get(
    source: &SkillSource,
    names: &[String],
    get_all: bool,
    full: bool,
    refs: &[String],
    json_mode: bool,
) {
    let all_skills = source.skills();

    let targets: Vec<&SkillInfo> = if get_all {
        all_skills.iter().filter(|s| !s.hidden).collect()
    } else {
        let mut targets = Vec::new();
        for name in names {
            match all_skills.iter().find(|s| s.name == *name) {
                Some(s) => targets.push(s),
                None => {
                    if json_mode {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "success": false,
                                "error": skill_not_found(name),
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("{} {}", color::error_indicator(), skill_not_found(name));
                    }
                    exit(1);
                }
            }
        }
        targets
    };

    if targets.is_empty() {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "success": false,
                    "error": "No skill name provided. Usage: agent-browser skills get <name>",
                }))
                .unwrap_or_default()
            );
        } else {
            eprintln!(
                "{} No skill name provided. Usage: agent-browser skills get <name>",
                color::error_indicator()
            );
        }
        exit(1);
    }

    if !refs.is_empty() {
        if get_all || full || targets.len() != 1 {
            print_error(
                json_mode,
                "--ref needs exactly one skill name and cannot be combined with --all or --full. Usage: agent-browser skills get <name> --ref <ref>",
            );
            exit(1);
        }
        run_get_refs(targets[0], refs, json_mode);
        return;
    }

    if json_mode {
        let items: Vec<serde_json::Value> = targets
            .iter()
            .map(|s| {
                let mut obj = json!({
                    "name": s.name,
                    "content": s.content,
                });
                if full && !s.files.is_empty() {
                    let files: Vec<serde_json::Value> = s
                        .files
                        .iter()
                        .map(|(path, content)| json!({ "path": path, "content": content }))
                        .collect();
                    obj["files"] = json!(files);
                }
                obj
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&json!({ "success": true, "data": items })).unwrap_or_default()
        );
    } else {
        for (i, s) in targets.iter().enumerate() {
            if i > 0 {
                println!("\n---\n");
            }
            print!("{}", s.content);
            if !s.content.ends_with('\n') {
                println!();
            }
            if full {
                for (path, content) in &s.files {
                    println!("\n--- {} ---\n", path);
                    print!("{}", content);
                    if !content.ends_with('\n') {
                        println!();
                    }
                }
            }
        }
    }
}

fn run_path(source: &SkillSource, name: Option<&str>, json_mode: bool) {
    match name {
        Some(name) => {
            let all_skills = source.skills();
            match all_skills.iter().find(|s| s.name == name) {
                Some(SkillInfo { dir: None, .. }) => print_embedded_location(
                    json!({ "name": name, "location": "embedded" }),
                    json_mode,
                ),
                Some(SkillInfo { dir: Some(dir), .. }) => {
                    let path = dir.to_string_lossy().to_string();
                    if json_mode {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "success": true,
                                "data": { "name": name, "path": path },
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!("{}", path);
                    }
                }
                None => {
                    if json_mode {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "success": false,
                                "error": skill_not_found(name),
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("{} {}", color::error_indicator(), skill_not_found(name));
                    }
                    exit(1);
                }
            }
        }
        None => {
            let SkillSource::Dirs(dirs) = source else {
                print_embedded_location(json!({ "location": "embedded", "paths": [] }), json_mode);
                return;
            };
            let paths: Vec<String> = dirs
                .iter()
                .map(|d| d.to_string_lossy().to_string())
                .collect();
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "success": true,
                        "data": { "paths": paths },
                    }))
                    .unwrap_or_default()
                );
            } else {
                for p in &paths {
                    println!("{}", p);
                }
            }
        }
    }
}

/// `skills path` for embedded skills, which have no directory to print.
fn print_embedded_location(data: serde_json::Value, json_mode: bool) {
    if json_mode {
        println!(
            "{}",
            serde_json::to_string(&json!({ "success": true, "data": data })).unwrap_or_default()
        );
    } else {
        println!(
            "Skills are embedded in this binary. Run `agent-browser skills get <name>` to print one."
        );
    }
}

pub fn run_skills(args: &[String], json_mode: bool) {
    let Some(source) = SkillSource::find() else {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "success": false,
                    "error": "Skills directory not found. Install skills under ~/.agent-browser/ or set AGENT_BROWSER_SKILLS_DIR.",
                }))
                .unwrap_or_default()
            );
        } else {
            eprintln!(
                "{} Skills directory not found. Install skills under ~/.agent-browser/ or set AGENT_BROWSER_SKILLS_DIR.",
                color::error_indicator()
            );
        }
        exit(1);
    };

    let subcommand = args.get(1).map(|s| s.as_str());

    match subcommand {
        None | Some("list") => run_list(&source, json_mode),
        Some("get") => {
            let parsed = match parse_get_args(&args[2..]) {
                Ok(parsed) => parsed,
                Err(message) => {
                    print_error(json_mode, message);
                    exit(1);
                }
            };
            for flag in &parsed.ignored {
                eprintln!(
                    "{} Unknown flag ignored: {}",
                    color::warning_indicator(),
                    flag
                );
            }
            run_get(
                &source,
                &parsed.names,
                parsed.all,
                parsed.full,
                &parsed.refs,
                json_mode,
            );
        }
        Some("path") => {
            let mut operands = args[2..].iter().map(|s| s.as_str());
            let mut name = operands.next();
            if name == Some("--") {
                name = operands.next().or(name);
            }
            run_path(&source, name, json_mode);
        }
        Some(unknown) => {
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "success": false,
                        "error": format!("Unknown skills subcommand: {}", unknown),
                    }))
                    .unwrap_or_default()
                );
            } else {
                eprintln!(
                    "{} Unknown skills subcommand: {}",
                    color::error_indicator(),
                    unknown
                );
            }
            exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn create_test_skill(dir: &Path, name: &str, description: &str) {
        let skill_dir = dir.join(name);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: {}\ndescription: {}\n---\n\n# {}\n\nContent here.\n",
                name, description, name
            ),
        )
        .unwrap();
    }

    #[test]
    fn get_operands_after_the_marker_are_names() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parsed = parse_get_args(&args(&["--full", "--", "--all", "-x"])).unwrap();
        assert_eq!(parsed.names, ["--all", "-x"]);
        assert!(parsed.full && !parsed.all && parsed.ignored.is_empty());
        let parsed = parse_get_args(&args(&["--foo", "core"])).unwrap();
        assert_eq!(parsed.ignored, ["--foo"]);
        assert_eq!(parsed.names, ["core"]);
    }

    #[test]
    fn test_parse_frontmatter_basic() {
        let content = "---\nname: test-skill\ndescription: A test skill.\n---\n\n# Test\n";
        let (name, desc, hidden) = parse_frontmatter(content).unwrap();
        assert_eq!(name, "test-skill");
        assert_eq!(desc, "A test skill.");
        assert!(!hidden);
    }

    #[test]
    fn test_parse_frontmatter_multiline_description() {
        let content =
            "---\nname: test\ndescription: First line\n  continued here\n  and here\n---\n";
        let (name, desc, hidden) = parse_frontmatter(content).unwrap();
        assert_eq!(name, "test");
        assert_eq!(desc, "First line continued here and here");
        assert!(!hidden);
    }

    #[test]
    fn test_parse_frontmatter_hidden_true() {
        let content = "---\nname: stub\ndescription: A bootstrap stub.\nhidden: true\n---\n";
        let (name, desc, hidden) = parse_frontmatter(content).unwrap();
        assert_eq!(name, "stub");
        assert_eq!(desc, "A bootstrap stub.");
        assert!(hidden);
    }

    #[test]
    fn test_parse_frontmatter_hidden_false() {
        let content = "---\nname: visible\ndescription: Visible.\nhidden: false\n---\n";
        let (_, _, hidden) = parse_frontmatter(content).unwrap();
        assert!(!hidden);
    }

    #[test]
    fn test_parse_frontmatter_no_frontmatter() {
        let content = "# Just a heading\n\nNo frontmatter here.\n";
        assert!(parse_frontmatter(content).is_none());
    }

    #[test]
    fn test_parse_frontmatter_missing_name() {
        let content = "---\ndescription: No name field\n---\n";
        assert!(parse_frontmatter(content).is_none());
    }

    #[test]
    fn test_discover_skills_single_dir() {
        let tmp = tempfile::tempdir().unwrap();
        create_test_skill(tmp.path(), "alpha", "Alpha skill");
        create_test_skill(tmp.path(), "beta", "Beta skill");

        // Non-skill directory (no SKILL.md)
        fs::create_dir_all(tmp.path().join("not-a-skill")).unwrap();
        fs::write(tmp.path().join("not-a-skill").join("README.md"), "hi").unwrap();

        let dirs = vec![tmp.path().to_path_buf()];
        let skills = discover_skills(&dirs);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "alpha");
        assert_eq!(skills[1].name, "beta");
    }

    #[test]
    fn test_discover_skills_multiple_dirs() {
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        create_test_skill(tmp1.path(), "alpha", "Alpha skill");
        create_test_skill(tmp2.path(), "beta", "Beta skill");
        create_test_skill(tmp2.path(), "gamma", "Gamma skill");

        let dirs = vec![tmp1.path().to_path_buf(), tmp2.path().to_path_buf()];
        let skills = discover_skills(&dirs);
        assert_eq!(skills.len(), 3);
        assert_eq!(skills[0].name, "alpha");
        assert_eq!(skills[1].name, "beta");
        assert_eq!(skills[2].name, "gamma");
    }

    #[test]
    fn test_truncate_description() {
        assert_eq!(truncate_description("short", 10), "short");
        assert_eq!(
            truncate_description("this is a longer description that should be truncated", 20),
            "this is a longer..."
        );
    }

    #[test]
    fn test_truncate_description_multibyte() {
        let desc = "Browse \u{00e9}l\u{00e9}ments and \u{65e5}\u{672c}\u{8a9e} pages quickly";
        let result = truncate_description(desc, 20);
        assert!(result.ends_with("..."));
        assert!(result.len() <= 30);
    }

    #[test]
    fn test_collect_supplementary_files() {
        let tmp = tempfile::tempdir().unwrap();
        let refs_dir = tmp.path().join("references");
        fs::create_dir_all(&refs_dir).unwrap();
        fs::write(refs_dir.join("auth.md"), "# Auth\n").unwrap();
        fs::write(refs_dir.join("commands.md"), "# Commands\n").unwrap();

        let templates_dir = tmp.path().join("templates");
        fs::create_dir_all(&templates_dir).unwrap();
        fs::write(templates_dir.join("example.sh"), "#!/bin/bash\n").unwrap();

        let files = collect_supplementary_files(tmp.path());
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].0, "references/auth.md");
        assert_eq!(files[1].0, "references/commands.md");
        assert_eq!(files[2].0, "templates/example.sh");
    }

    #[test]
    fn test_resolve_ref_accepts_path_file_name_and_stem() {
        let files = vec![
            (
                "references/commands.md".to_string(),
                "# Commands\n".to_string(),
            ),
            (
                "templates/form-automation.sh".to_string(),
                "#!/bin/bash\n".to_string(),
            ),
        ];
        for wanted in [
            "references/commands.md",
            "./references/commands.md",
            "commands.md",
            "commands",
        ] {
            assert_eq!(
                resolve_ref(&files, wanted).unwrap().0,
                "references/commands.md"
            );
        }
        assert_eq!(
            resolve_ref(&files, "form-automation").unwrap().0,
            "templates/form-automation.sh"
        );
    }

    #[test]
    fn test_resolve_ref_rejects_missing_ambiguous_and_outside_paths() {
        let files = vec![
            ("references/auth.md".to_string(), String::new()),
            ("templates/auth.sh".to_string(), String::new()),
        ];
        assert!(resolve_ref(&files, "missing")
            .unwrap_err()
            .contains("not found"));
        assert!(resolve_ref(&files, "auth")
            .unwrap_err()
            .contains("Ambiguous"));
        assert!(resolve_ref(&files, "../SKILL.md").is_err());
        assert!(resolve_ref(&files, "/etc/passwd").is_err());
    }

    #[test]
    fn test_bundled_core_skill_routes_every_reference_and_skill() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../skill-data");
        let core = fs::read_to_string(root.join("core/SKILL.md")).unwrap();
        for (path, _) in collect_supplementary_files(&root.join("core")) {
            if path.starts_with("references/") {
                assert!(
                    core.contains(&format!("`{}`", path)),
                    "core SKILL.md does not route to {}",
                    path
                );
            }
        }
        for skill in discover_skills(&[root]) {
            if skill.name != "core" && !skill.hidden {
                assert!(
                    core.contains(&format!("| `{}` |", skill.name)),
                    "core SKILL.md does not route to the {} skill",
                    skill.name
                );
            }
        }
    }

    #[test]
    fn test_embedded_skills_match_skill_data() {
        let core = EmbeddedSkillData::get("core/SKILL.md").unwrap();
        assert!(
            matches!(core.data, std::borrow::Cow::Borrowed(_)),
            "skills were read from disk instead of the binary"
        );

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../skill-data");
        let on_disk = discover_skills(&[root]);
        let embedded = discover_embedded_skills();
        assert!(embedded
            .iter()
            .any(|s| s.name == "core" && !s.files.is_empty()));
        assert_eq!(embedded.len(), on_disk.len());
        for (embedded, on_disk) in embedded.iter().zip(&on_disk) {
            assert_eq!(embedded.name, on_disk.name);
            assert_eq!(embedded.description, on_disk.description);
            assert_eq!(embedded.hidden, on_disk.hidden);
            assert_eq!(embedded.content, on_disk.content, "{}", embedded.name);
            assert_eq!(embedded.files, on_disk.files, "{}", embedded.name);
        }
    }
}
