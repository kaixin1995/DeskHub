//! OpsSkills 自定义运维技能加载器（从便携目录 `data/skills/*.md` 加载并按关键词匹配注入系统提示）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpsSkill {
    pub name: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub instructions: String,
    pub source_path: Option<PathBuf>,
}

/// 解析单个 Markdown 技能文件（支持可选 `---` YAML frontmatter）。
pub fn parse_skill_markdown(raw: &str, fallback_name: &str, source: Option<PathBuf>) -> OpsSkill {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    let mut name = fallback_name.to_string();
    let mut description = String::new();
    let mut keywords: Vec<String> = Vec::new();
    let mut body = trimmed;

    if let Some(rest) = trimmed.strip_prefix("---")
        && let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            body = rest[end_idx + 4..].trim();
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    match key.as_str() {
                        "name" if !val.is_empty() => name = val.to_string(),
                        "description" => description = val.to_string(),
                        "keywords" | "tags" => {
                            keywords = val
                                .trim_matches(['[', ']'])
                                .split(',')
                                .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                        }
                        _ => {}
                    }
                }
            }
        }

    OpsSkill {
        name,
        description,
        keywords,
        instructions: body.to_string(),
        source_path: source,
    }
}

/// 扫描目录加载全部 `.md` 技能文件。
pub fn load_ops_skills(dir: &Path) -> Vec<OpsSkill> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()).map(|s| s.eq_ignore_ascii_case("md")) != Some(true) {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let fallback = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("skill")
                .to_string();
            skills.push(parse_skill_markdown(&raw, &fallback, Some(path)));
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// 根据用户输入匹配命中的技能（无关键词的技能默认全局生效）。
pub fn select_matching_skills<'a>(skills: &'a [OpsSkill], user_prompt: &str) -> Vec<&'a OpsSkill> {
    let lower = user_prompt.to_ascii_lowercase();
    skills
        .iter()
        .filter(|s| {
            s.keywords.is_empty()
                || s.keywords
                    .iter()
                    .any(|kw| lower.contains(&kw.to_ascii_lowercase()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_matches_keywords() {
        let md = "---\nname: nginx-triage\ndescription: Nginx 502 排查\nkeywords: [nginx, 502, upstream]\n---\n先运行 nginx -t 再查 error.log";
        let skill = parse_skill_markdown(md, "fallback", None);
        assert_eq!(skill.name, "nginx-triage");
        assert_eq!(skill.keywords.len(), 3);
        assert_eq!(select_matching_skills(std::slice::from_ref(&skill), "帮我看下 Nginx 502 错误").len(), 1);
        assert_eq!(select_matching_skills(&[skill], "查看磁盘占用").len(), 0);
    }
}
