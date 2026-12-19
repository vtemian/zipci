use super::{App, Extension, Http, Json, Path, Query, State, Value, archive, logs, query};
use crate::{github::web::Grant, results};
use axum::http::header;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Artifact {
    path: String,
}

pub(super) async fn download(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Path((alias, id)): Path<(String, u64)>,
    Query(file): Query<Artifact>,
) -> Http<impl axum::response::IntoResponse> {
    let repo = app.repo(&user, &alias)?;
    let bytes = query(move || {
        anyhow::ensure!(
            archive::detail(&repo.state, id)?["data_expired"] != true,
            "artifacts expired"
        );
        results::download(
            &logs::attempt(&repo.state, id).join("artifacts"),
            &file.path,
        )
    })
    .await?
    .0;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox",
            ),
        ],
        bytes,
    ))
}

pub(super) async fn report(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Path((alias, id)): Path<(String, u64)>,
) -> Http<Json<Value>> {
    let repo = app.repo(&user, &alias)?;
    query(move || {
        anyhow::ensure!(
            archive::detail(&repo.state, id)?["data_expired"] != true,
            "artifacts expired"
        );
        let db = archive::open(&repo.state)?;
        // One database per repository and branch. Keep PRs in their own
        // histories and skip cancellations, stale and pre-dispatch failures.
        let mut query = db.prepare(
            "SELECT id FROM (SELECT prev.id FROM runs prev JOIN runs current ON current.id=?1
             WHERE prev.id < ?1 AND json_extract(prev.summary,'$.phase') IN ('failure','success')
                AND json_extract(prev.summary,'$.target.review.number')
                 IS json_extract(current.summary,'$.target.review.number')
             ORDER BY prev.id DESC LIMIT 10)
             LEFT JOIN completed USING(id) WHERE coalesce(expired,0)=0 ORDER BY id DESC",
        )?;
        let dir = |i| logs::attempt(&repo.state, i).join("artifacts");
        let previous = query
            .query_map([id], |row| Ok(dir(row.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        results::report(&dir(id), &previous)
    })
    .await
}
