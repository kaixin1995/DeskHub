//! 远程精确编辑 Diff 与写前漂移校验（严格遵守红线 #23：匹配 0 处或 >1 处绝不静默误改；写入前校验 SHA-256 防止覆盖他人改动）。

use sha2::{Digest, Sha256};
use similar::TextDiff;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EditError {
    #[error("未找到要替换的目标片段，已中止编辑以防误改。")]
    NotFound,
    #[error("目标片段在文件中匹配到 {0} 处（需唯一匹配），请补充更多上下文后重试。")]
    AmbiguousMatch(usize),
    #[error("审批等待期间远端文件已被外部修改（哈希漂移），已中止写入防止静默覆盖。")]
    RemoteDriftDetected,
}

#[derive(Debug, Clone)]
pub struct EditPlan {
    pub original_sha256: String,
    pub updated_content: String,
    pub unified_diff: String,
}

pub fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn prepare_exact_edit(
    path: &str,
    original: &str,
    old_snippet: &str,
    new_snippet: &str,
) -> Result<EditPlan, EditError> {
    if old_snippet.is_empty() {
        return Err(EditError::NotFound);
    }
    let count = original.matches(old_snippet).count();
    if count == 0 {
        return Err(EditError::NotFound);
    }
    if count > 1 {
        return Err(EditError::AmbiguousMatch(count));
    }

    let updated = original.replacen(old_snippet, new_snippet, 1);
    let diff = TextDiff::from_lines(original, &updated)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();

    Ok(EditPlan {
        original_sha256: sha256_hex(original),
        updated_content: updated,
        unified_diff: diff,
    })
}

/// 写入前二次校验远端最新内容哈希，发现漂移立即拒绝覆盖（红线 #23）。
pub fn verify_no_remote_drift(plan: &EditPlan, latest_remote_content: &str) -> Result<(), EditError> {
    if sha256_hex(latest_remote_content) != plan.original_sha256 {
        return Err(EditError::RemoteDriftDetected);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_unique_match_and_drift_guard() {
        let orig = "worker_processes 1;\nworker_connections 1024;\n";
        let plan = prepare_exact_edit("/etc/nginx/nginx.conf", orig, "worker_processes 1;", "worker_processes auto;").unwrap();
        assert!(plan.unified_diff.contains("-worker_processes 1;"));
        assert!(plan.unified_diff.contains("+worker_processes auto;"));

        // 无漂移通过
        assert!(verify_no_remote_drift(&plan, orig).is_ok());
        // 他人修改后拒绝覆盖
        let modified_by_other = "worker_processes 2;\nworker_connections 1024;\n";
        assert!(matches!(verify_no_remote_drift(&plan, modified_by_other), Err(EditError::RemoteDriftDetected)));

        // 多处匹配拒绝
        assert!(matches!(
            prepare_exact_edit("a.conf", "foo\nfoo\n", "foo", "bar"),
            Err(EditError::AmbiguousMatch(2))
        ));
    }
}
