// A lost COMMIT reply is not evidence of rollback. Check a marker from
// the same atomic write on a separate connection, still under the gate.
use crate::http::error::{Error, Result};
use crate::state::App;

pub(crate) enum Publication<'a> {
    Image(&'a str),
    Source(&'a str),
    Batch(&'a str),
    State(&'a str, &'a str),
}

impl Publication<'_> {
    pub(crate) async fn confirm(self, app: &App, result: sqlx::Result<()>) -> Result<()> {
        let Err(err) = result else { return Ok(()) };
        let original = Error::from(err);
        let proof = match self {
            Self::Image(asset) => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM fnos_ready r JOIN variants v USING(asset)
                 WHERE r.asset=? AND v.purpose='candidate' AND v.verified=1)",
            )
            .bind(asset),
            Self::Source(id) => sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM variants WHERE id=? AND purpose='source')",
            )
            .bind(id),
            Self::Batch(id) => sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM imports WHERE id=?1 AND state='committed')
                 AND NOT EXISTS(SELECT 1 FROM assets a LEFT JOIN fnos_items f ON f.asset=a.id
                                WHERE a.batch=?1 AND f.submitted IS NOT 1)",
            )
            .bind(id),
            Self::State(id, state) => {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM fnos_tasks WHERE id=? AND state=?)")
                    .bind(id)
                    .bind(state)
            }
        };
        match proof.fetch_one(&app.db).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(original),
            Err(_) => Err(Error(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "操作结果待确认，请先刷新核对，避免重复提交",
            )),
        }
    }
}

#[tokio::test]
async fn lost_commit_reply_requires_durable_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let control =
        crate::backup::Control::init(root.into(), root.join("objects"), Default::default())
            .await
            .unwrap();
    let app = crate::bootstrap::open_library(control, false)
        .await
        .unwrap();
    let lost = || Err(sqlx::Error::Io(std::io::ErrorKind::BrokenPipe.into()));
    let (_guard, mut tx) = app.import_write("test").await.unwrap();
    // Isolated rows modelling an image before and after the batch is published.
    sqlx::raw_sql(
        "INSERT INTO users(id,username,hash,admin,first_login) VALUES('u','owner','test',1,0);
         INSERT INTO fnos_tasks(id,owner,request,created,expires,state,total) VALUES('t','u','r',1,100,'running',1);
         INSERT INTO imports(id,owner,request,created,state,fnos_task) VALUES('b','u','r',1,'open','t');
         INSERT INTO assets(id,owner,batch,name,title,kind,grouping,position,created,original_size) VALUES('a','u','b','a.png','a','image','',0,1,1);
         INSERT INTO fnos_items(asset,task,ordinal,root,path,stamp) VALUES('a','t',0,'','','');
         INSERT INTO variants(id,asset,purpose,mime,size,verified) VALUES('v','a','candidate','image/png',1,1);
         INSERT INTO fnos_ready(asset,outcome) VALUES('a','kept');",
    ).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    Publication::Image("a").confirm(&app, lost()).await.unwrap();
    assert!(Publication::Batch("b").confirm(&app, lost()).await.is_err());
    sqlx::query("UPDATE imports SET state='committed'")
        .execute(&app.db)
        .await
        .unwrap();
    assert!(Publication::Batch("b").confirm(&app, lost()).await.is_err());
    sqlx::query("UPDATE fnos_items SET submitted=1")
        .execute(&app.db)
        .await
        .unwrap();
    Publication::Batch("b").confirm(&app, lost()).await.unwrap();
}
