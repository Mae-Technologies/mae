use std::sync::Arc;

use mae::context::{
    ContextAccessor, DB_LOGIN_APP, DB_LOGIN_QUEUE, PgContext, QUEUE_SERVICE_NAME, RequestContext,
    pool_for_caller
};
use mae::session::Session;
use mae::testing::must::{MustExpect, must_eq};
use sqlx::PgPool;

fn lazy_pool() -> Arc<PgPool> {
    Arc::new(
        PgPool::connect_lazy("postgres://fake:fake@127.0.0.1:9/fake").must_expect("connect_lazy")
    )
}

#[tokio::test]
async fn pg_context_new_initializes_empty_transaction_slot() {
    let pool = lazy_pool();
    let ctx = PgContext::new(pool).expect("pg context");
    must_eq(ctx.db_pool.is_closed(), false);
}

#[tokio::test]
async fn queue_caller_with_a_writer_pool_records_the_queue_login() {
    let app = lazy_pool();
    let writer = lazy_pool();
    let (pool, login) =
        pool_for_caller(Some(QUEUE_SERVICE_NAME), Arc::clone(&app), Some(Arc::clone(&writer)));
    must_eq(login, DB_LOGIN_QUEUE);
    must_eq(Arc::ptr_eq(&pool, &writer), true);

    let (pool, login) = pool_for_caller(Some(QUEUE_SERVICE_NAME), Arc::clone(&app), None);
    must_eq(login, DB_LOGIN_APP);
    must_eq(Arc::ptr_eq(&pool, &app), true);

    let (pool, login) = pool_for_caller(Some("ru_api_service"), Arc::clone(&app), Some(writer));
    must_eq(login, DB_LOGIN_APP);
    must_eq(Arc::ptr_eq(&pool, &app), true);

    let (_, login) = pool_for_caller(None, app, None);
    must_eq(login, DB_LOGIN_APP);
}

#[tokio::test]
async fn from_request_records_queue_only_for_the_queue_caller() {
    use actix_web::dev::Payload;
    use actix_web::test::TestRequest;
    use actix_web::web::Data;
    use actix_web::{FromRequest, HttpMessage};
    use mae::context::{CALLER_SERVICE_HEADER, QueueWriterPool};
    use mae::grants::Grants;
    use mae::session::Session;

    let app = (*lazy_pool()).clone();
    let writer = (*lazy_pool()).clone();
    let session = Session { user: Some(7), roles: Grants::<()>::open() };

    let queue_req = TestRequest::default()
        .insert_header((CALLER_SERVICE_HEADER, QUEUE_SERVICE_NAME))
        .app_data(Data::new(app.clone()))
        .app_data(Data::new(QueueWriterPool(Arc::new(writer.clone()))))
        .app_data(Data::new(()))
        .to_http_request();
    queue_req.extensions_mut().insert(session.clone());
    let queue_ctx =
        <RequestContext<()> as FromRequest>::from_request(&queue_req, &mut Payload::None)
            .await
            .expect("queue context");
    must_eq(queue_ctx.pg_context.db_login(), DB_LOGIN_QUEUE);

    let other = TestRequest::default()
        .insert_header((CALLER_SERVICE_HEADER, "ru_api_service"))
        .app_data(Data::new(app))
        .app_data(Data::new(QueueWriterPool(Arc::new(writer))))
        .app_data(Data::new(()))
        .to_http_request();
    other.extensions_mut().insert(session);
    let other_ctx = <RequestContext<()> as FromRequest>::from_request(&other, &mut Payload::None)
        .await
        .expect("app context");
    must_eq(other_ctx.pg_context.db_login(), DB_LOGIN_APP);
}

#[tokio::test]
async fn request_context_exposes_session_user_via_accessor() {
    let pool = lazy_pool();
    let session = Arc::new(Session { user: Some(42), roles: mae::grants::Grants::open() });
    let custom = Arc::new(());

    let ctx = RequestContext::new(pool, session, custom).await.expect("request context");
    must_eq(ctx.session_user(), Some(42));
    must_eq(ctx.session().session_or_err().expect("session"), 42);
}
