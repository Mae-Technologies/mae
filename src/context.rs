//! Per-request context: Postgres pool/transaction, session, and service-specific config.
//!
//! Services alias this as `type RequestContext = mae::context::RequestContext<AppContext>`
//! and inject it via `mae::middleware` extractors installed by `#[run_app]`.

use crate::grants::GrantConfig;
use crate::session::Session;
use actix_web::web::{Data, ReqData};
use actix_web::{
    Error, FromRequest, HttpMessage, HttpRequest,
    dev::Payload,
    error::{ErrorInternalServerError, ErrorUnauthorized},
    web
};
use anyhow::{Context, Result};
use futures_util::future::{Ready, ready};
use sqlx::{PgPool, PgTransaction};
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

/// Database LOGIN recorded by [`PgContext::new`]. Today's services use this role.
/// [`crate::posting::confirm_ctx`] refuses it.
pub const DB_LOGIN_APP: &str = "app";

/// Database LOGIN that will be a member of NOLOGIN `queue_user`.
/// The only role [`crate::posting::confirm_ctx`] accepts.
pub const DB_LOGIN_QUEUE: &str = "queue";

/// Header [`crate::service::HttpServiceClient`] sends when the caller names itself.
pub const CALLER_SERVICE_HEADER: &str = "X-Caller-Service";

/// Value of [`CALLER_SERVICE_HEADER`] for `ru_queue_service`.
/// The writer pool is attached only for this caller.
pub const QUEUE_SERVICE_NAME: &str = "ru_queue_service";

/// Second pool, connected as the `queue` login.
///
/// Register it as `web::Data<QueueWriterPool>` beside the default `PgPool`.
/// [`RequestContext`] uses it only when [`CALLER_SERVICE_HEADER`] is
/// [`QUEUE_SERVICE_NAME`]. Every other caller keeps the `app` pool.
#[derive(Clone)]
pub struct QueueWriterPool(pub Arc<PgPool>);

/// Pick the pool and the login recorded on the context.
///
/// A missing writer pool stays on `app` even when the caller header matches.
pub fn pool_for_caller(
    caller: Option<&str>,
    app_pool: Arc<PgPool>,
    writer: Option<Arc<PgPool>>
) -> (Arc<PgPool>, &'static str) {
    if caller == Some(QUEUE_SERVICE_NAME)
        && let Some(writer) = writer
    {
        return (writer, DB_LOGIN_QUEUE);
    }
    (app_pool, DB_LOGIN_APP)
}

#[derive(Clone)]
pub struct RequestContext<T: Clone + GrantConfig> {
    pub pg_context: Arc<PgContext>,
    pub session: Arc<Session<T::Snapshot>>,
    pub custom: Arc<T>
}

impl<T: Clone + GrantConfig> RequestContext<T> {
    pub async fn from_request(
        db_pool: Data<PgPool>,
        session: ReqData<Session<T::Snapshot>>,
        custom: Data<T>
    ) -> Result<Self> {
        Self::assemble(
            db_pool.into_inner(),
            Arc::new(session.into_inner()),
            custom.into_inner(),
            DB_LOGIN_APP
        )
    }
    pub async fn new(
        db_pool: Arc<PgPool>,
        session: Arc<Session<T::Snapshot>>,
        custom: Arc<T>
    ) -> Result<Self> {
        Self::assemble(db_pool, session, custom, DB_LOGIN_APP)
    }

    /// Same as [`new`](Self::new), but records `db_login` on the [`PgContext`].
    ///
    /// Middleware that holds the `queue` pool passes [`DB_LOGIN_QUEUE`].
    /// The string is the caller's role name. It is not read from the pool.
    pub async fn for_login(
        db_pool: Arc<PgPool>,
        session: Arc<Session<T::Snapshot>>,
        custom: Arc<T>,
        db_login: &str
    ) -> Result<Self> {
        Self::assemble(db_pool, session, custom, db_login)
    }

    fn assemble(
        db_pool: Arc<PgPool>,
        session: Arc<Session<T::Snapshot>>,
        custom: Arc<T>,
        db_login: &str
    ) -> Result<Self> {
        let pg_context = Arc::new(PgContext::for_login(db_pool, db_login)?);
        Ok(RequestContext { pg_context, session, custom })
    }
}
impl<T> FromRequest for RequestContext<T>
where
    T: Clone + GrantConfig + 'static
{
    type Error = Error;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        let app_pool = match req.app_data::<web::Data<PgPool>>() {
            Some(pool) => pool.clone().into_inner(),
            None => {
                return ready(Err(ErrorInternalServerError("missing PgPool app data")));
            }
        };
        let caller = req.headers().get(CALLER_SERVICE_HEADER).and_then(|value| value.to_str().ok());
        let writer = req.app_data::<web::Data<QueueWriterPool>>().map(|pool| Arc::clone(&pool.0));
        let (db_pool, db_login) = pool_for_caller(caller, app_pool, writer);

        let custom = match req.app_data::<web::Data<T>>() {
            Some(custom) => custom.clone().into_inner(),
            None => {
                return ready(Err(ErrorInternalServerError("missing custom app data")));
            }
        };

        let session = match req.extensions().get::<Session<T::Snapshot>>().cloned() {
            Some(session) => Arc::new(session),
            None => {
                return ready(Err(ErrorUnauthorized("missing request session")));
            }
        };

        ready(Self::assemble(db_pool, session, custom, db_login).map_err(ErrorInternalServerError))
    }
}

/// Pool and transaction for one request.
/// Company grants live on [`Session`](crate::session::Session), not here.
/// The snapshot type is [`GrantConfig::Snapshot`](crate::grants::GrantConfig::Snapshot).
///
/// `db_login` is the database LOGIN the caller recorded at construction.
/// [`crate::posting::confirm_ctx`] reads that label. It does not query
/// `current_user` and it does not call the pool.
#[derive(Clone)]
pub struct PgContext {
    pub tx: Arc<Mutex<Option<PgTransaction<'static>>>>,
    pub db_pool: Arc<PgPool>,
    db_login: String
}

impl PgContext {
    /// Record [`DB_LOGIN_APP`]. Existing callers keep this constructor.
    pub fn new(db_pool: Arc<PgPool>) -> Result<Self> {
        Self::for_login(db_pool, DB_LOGIN_APP)
    }

    /// Record `db_login` as supplied by the caller.
    ///
    /// An empty string is stored and later refused. This does not connect.
    pub fn for_login(db_pool: Arc<PgPool>, db_login: &str) -> Result<Self> {
        let tx = Arc::new(Mutex::new(None));
        Ok(PgContext { tx, db_pool, db_login: db_login.to_owned() })
    }

    /// Login recorded by [`new`](Self::new) or [`for_login`](Self::for_login).
    pub fn db_login(&self) -> &str {
        &self.db_login
    }

    pub async fn with_tx<R, F>(&self, f: F) -> Result<R>
    where
        F: for<'tx> FnOnce(&'tx mut PgTransaction) -> TxFuture<'tx, R>
    {
        let mut guard = self.tx.lock().await;

        if guard.is_none() {
            let tx =
                self.db_pool.begin().await.with_context(|| "unable to create pg-transaction")?;

            *guard = Some(tx);
        }

        let tx = guard.as_mut().context("transaction should be initialized")?;

        f(tx).await
    }

    pub async fn commit(&self) -> Result<()> {
        let mut g = self.tx.lock().await;

        if let Some(tx) = g.take() {
            tx.commit().await?;
        }
        Ok(())
    }
}

pub struct PgTxGuard<'g, 't> {
    guard: MutexGuard<'g, Option<PgTransaction<'t>>>
}

impl<'g, 't> Deref for PgTxGuard<'g, 't> {
    type Target = PgTransaction<'t>;

    fn deref(&self) -> &Self::Target {
        match self.guard.as_ref() {
            Some(tx) => tx,
            None => panic!("transaction should be initialized")
        }
    }
}

impl<'g, 't> DerefMut for PgTxGuard<'g, 't> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self.guard.as_mut() {
            Some(tx) => tx,
            None => panic!("transaction should be initialized")
        }
    }
}

pub type TxFuture<'tx, R> = Pin<Box<dyn Future<Output = Result<R>> + Send + 'tx>>;

pub trait ContextAccessor {
    type Snapshot: Clone;

    fn pg_context(&self) -> &PgContext;

    fn session(&self) -> &Session<Self::Snapshot>;

    fn session_user(&self) -> Option<i32> {
        self.session().user
    }
}

impl<C: Clone + GrantConfig> ContextAccessor for RequestContext<C> {
    type Snapshot = C::Snapshot;

    fn pg_context(&self) -> &PgContext {
        &self.pg_context
    }

    fn session(&self) -> &Session<Self::Snapshot> {
        &self.session
    }
}

#[cfg(test)]
mod tests {
    use super::RequestContext;
    use crate::context::ContextAccessor;
    use crate::grants::{GrantConfig, Grants};
    use crate::session::Session;
    use crate::testing::must::{MustExpect, must_be_true, must_eq};
    use actix_web::FromRequest;
    use actix_web::HttpMessage;
    use actix_web::test::TestRequest;
    use actix_web::web::Data;
    use serde::{Deserialize, Serialize};
    use std::sync::Arc;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Companies {
        sys_client: Option<Vec<i32>>
    }

    #[derive(Clone)]
    struct App;

    impl GrantConfig for App {
        type Snapshot = Companies;
    }

    async fn companies_from(grants: Grants<Companies>) -> Option<Vec<i32>> {
        let pool = sqlx::PgPool::connect_lazy("postgres://fake:fake@127.0.0.1:9/fake")
            .must_expect("lazy pool");
        let srv =
            TestRequest::get().app_data(Data::new(pool)).app_data(Data::new(App)).to_srv_request();
        srv.extensions_mut().insert(Session { user: Some(7), roles: grants });
        let (req, _payload) = srv.into_parts();
        let ctx = RequestContext::<App>::extract(&req).await.must_expect("ctx");
        must_eq(ctx.session().user, Some(7));
        ctx.session().roles.snapshot().and_then(|row| row.sys_client.clone())
    }

    /// The snapshot is the roles field of the session middleware inserted.
    #[tokio::test]
    async fn request_context_reads_the_session_grants() {
        must_be_true(companies_from(Grants::open()).await.is_none());
        must_eq(
            companies_from(Grants::defined(Companies { sys_client: Some(vec![4, 3]) })).await,
            Some(vec![4, 3])
        );
        must_eq(
            companies_from(Grants::defined(Companies { sys_client: Some(vec![]) })).await,
            Some(vec![])
        );

        let pool = sqlx::PgPool::connect_lazy("postgres://fake:fake@127.0.0.1:9/fake")
            .must_expect("lazy pool");
        let built = RequestContext::new(
            Arc::new(pool),
            Arc::new(Session {
                user: None,
                roles: Grants::defined(Companies { sys_client: Some(vec![9]) })
            }),
            Arc::new(App)
        )
        .await
        .must_expect("new");
        must_eq(
            built.session().roles.snapshot().and_then(|row| row.sys_client.clone()),
            Some(vec![9])
        );
    }
}
