use thiserror::Error;

#[derive(Debug, Error)]
pub enum DomainError {
    #[error("{0}")]
    Validation(String),
    #[error("凭据库错误：{0}")]
    Vault(String),
    #[error("资源不存在：{0}")]
    NotFound(String),
    #[error("冲突：{0}")]
    Conflict(String),
}
