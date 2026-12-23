//! Gate a books write on the database login recorded for this request.
//!
//! [`confirm_ctx`] reads [`PgContext::db_login`](crate::context::PgContext::db_login).
//! It does not start a transaction and it does not call the pool. The login is
//! whatever the caller stored when the context was built, not `current_user`.

use crate::context::{ContextAccessor, DB_LOGIN_QUEUE};
use thiserror::Error;

/// The request was not built for the `queue` LOGIN role.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("books write refused for database login `{login}`")]
pub struct ConfirmError {
    /// Role name recorded on the context. Empty when the caller stored nothing.
    pub login: String
}

/// Succeeds only when this request's [`PgContext`](crate::context::PgContext)
/// was recorded with database login `queue`.
///
/// A default pool (`app`), any other login (`fake`, empty), or a context that
/// was not recorded as `queue` is [`Err`]. This function runs no SQL.
pub fn confirm_ctx<C: ContextAccessor>(ctx: &C) -> Result<(), ConfirmError> {
    let login = ctx.pg_context().db_login();
    if login == DB_LOGIN_QUEUE {
        return Ok(());
    }
    Err(ConfirmError { login: login.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::confirm_ctx;
    use crate::context::RequestContext;
    use crate::grants::Grants;
    use crate::posting::ConfirmError;
    use crate::session::Session;
    use crate::testing::must::{MustExpect, must_be_ok, must_be_true, must_eq};
    use std::sync::Arc;

    fn lazy_pool() -> Arc<sqlx::PgPool> {
        Arc::new(
            sqlx::PgPool::connect_lazy("postgres://fake:fake@127.0.0.1:9/fake")
                .must_expect("lazy pool")
        )
    }

    fn session() -> Arc<Session<()>> {
        Arc::new(Session { user: None, roles: Grants::open() })
    }

    fn refusal(result: Result<(), ConfirmError>) -> ConfirmError {
        let err = result.err().must_expect("login refusal");
        let text = err.to_string();
        must_be_true(text.contains("refused"));
        must_be_true(!text.to_ascii_lowercase().contains("connection"));
        err
    }

    #[tokio::test]
    async fn default_request_context_is_refused_without_touching_the_pool() {
        let ctx =
            RequestContext::new(lazy_pool(), session(), Arc::new(())).await.must_expect("context");
        let err = refusal(confirm_ctx(&ctx));
        must_eq(err.login.as_str(), "app");
        must_eq(ctx.pg_context.db_login(), "app");
    }

    #[tokio::test]
    async fn queue_login_is_accepted_without_sql() {
        let ctx = RequestContext::for_login(lazy_pool(), session(), Arc::new(()), "queue")
            .await
            .must_expect("context");
        must_eq(ctx.pg_context.db_login(), "queue");
        must_be_ok(confirm_ctx(&ctx));
    }

    #[tokio::test]
    async fn other_logins_are_refused() {
        for login in ["app", "fake", "", "Queue"] {
            let ctx = RequestContext::for_login(lazy_pool(), session(), Arc::new(()), login)
                .await
                .must_expect("context");
            let err = refusal(confirm_ctx(&ctx));
            must_eq(err.login.as_str(), login);
        }
    }
}
