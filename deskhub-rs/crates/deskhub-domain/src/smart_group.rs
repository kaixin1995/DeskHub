use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartGroup {
    pub id: Uuid,
    pub name: String,
    pub rule_json: String,
    pub sort_order: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartRule {
    pub kind: String,
    pub op: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartRuleSet {
    pub match_mode: String,
    pub rules: Vec<SmartRule>,
}

impl SmartRuleSet {
    pub fn empty() -> Self {
        Self {
            match_mode: "any".to_string(),
            rules: Vec::new(),
        }
    }

    pub fn parse(json: Option<&str>) -> Self {
        let Some(raw) = json.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::empty();
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Self::empty();
        };
        let match_mode = match v.get("match").and_then(|m| m.as_str()) {
            Some("all") => "all".to_string(),
            _ => "any".to_string(),
        };
        let mut rules = Vec::new();
        if let Some(arr) = v.get("rules").and_then(|r| r.as_array()) {
            for item in arr {
                let kind = item.get("kind").and_then(|x| x.as_str());
                let op = item.get("op").and_then(|x| x.as_str());
                let value = item.get("value").and_then(|x| x.as_str());
                if let (Some(k), Some(o), Some(val)) = (kind, op, value)
                    && matches!(k, "name" | "host" | "tag" | "os" | "protocol" | "nameOrHost")
                    && matches!(o, "contains" | "equals" | "prefix")
                    && !val.trim().is_empty()
                {
                    rules.push(SmartRule {
                        kind: k.to_string(),
                        op: o.to_string(),
                        value: val.to_string(),
                    });
                }
            }
        } else {
            // 兼容旧版前端写入的 `{ nameOrHostContains, tagsAny, osType }` 扁平格式
            if let Some(kw) = v.get("nameOrHostContains").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                rules.push(SmartRule {
                    kind: "nameOrHost".into(),
                    op: "contains".into(),
                    value: kw.into(),
                });
            }
            if let Some(tags) = v.get("tagsAny").and_then(|x| x.as_array()) {
                for t in tags.iter().filter_map(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    rules.push(SmartRule {
                        kind: "tag".into(),
                        op: "equals".into(),
                        value: t.into(),
                    });
                }
            }
            if let Some(os) = v.get("osType").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                rules.push(SmartRule {
                    kind: "os".into(),
                    op: "equals".into(),
                    value: os.into(),
                });
            }
            return Self {
                match_mode: "all".into(),
                rules,
            };
        }
        Self { match_mode, rules }
    }

    pub fn serialize(&self) -> String {
        serde_json::json!({
            "v": 1,
            "match": self.match_mode,
            "rules": self.rules,
        })
        .to_string()
    }

    pub fn matches(&self, name: &str, host: &str, tags: &[String]) -> bool {
        self.matches_extended(name, host, tags, "", "")
    }

    pub fn matches_server(&self, srv: &crate::Server) -> bool {
        let os_str = match srv.os_type {
            crate::OsType::Windows => "windows",
            crate::OsType::Linux => "linux",
        };
        let proto_str = match srv.effective_protocol() {
            crate::ConnectionProtocol::Rdp => "rdp",
            crate::ConnectionProtocol::Ssh => "ssh",
            crate::ConnectionProtocol::Krp => "krp",
            crate::ConnectionProtocol::Auto => "auto",
        };
        self.matches_extended(&srv.name, &srv.host, &srv.parsed_tags(), os_str, proto_str)
    }

    pub fn matches_extended(
        &self,
        name: &str,
        host: &str,
        tags: &[String],
        os_type: &str,
        protocol: &str,
    ) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let all = self.match_mode == "all";
        for rule in &self.rules {
            let hit = match rule.kind.as_str() {
                "host" => apply_rule(rule, host),
                "nameOrHost" => apply_rule(rule, name) || apply_rule(rule, host),
                "tag" => tags.iter().any(|t| apply_rule(rule, t)),
                "os" => !os_type.is_empty() && apply_rule(rule, os_type),
                "protocol" => !protocol.is_empty() && apply_rule(rule, protocol),
                _ => apply_rule(rule, name),
            };
            if hit && !all {
                return true;
            }
            if !hit && all {
                return false;
            }
        }
        all
    }
}

fn apply_rule(rule: &SmartRule, target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    let v = rule.value.to_ascii_lowercase();
    match rule.op.as_str() {
        "equals" => t == v,
        "prefix" => t.starts_with(&v),
        _ => t.contains(&v),
    }
}
