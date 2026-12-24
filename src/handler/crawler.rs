use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};

use crate::{
    config::Config,
    persistence::repository::{series::SeriesRepository, volume::VolumeRepository},
    telemetry::CrawlRun,
    usecase::pages::{aobuta::Aobuta, danmachi::Danmachi, page::Page},
};

#[tracing::instrument(skip_all)]
pub async fn crawl_pages(headers: HeaderMap, State(config): State<Config>) -> impl IntoResponse {
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    if config
        .crawler_password
        .is_some_and(|password| token.is_none_or(|token| token != format!("Bearer {password}")))
    {
        return (StatusCode::UNAUTHORIZED).into_response();
    }
    let series_repository = SeriesRepository::new(&config.db_pool);
    let volume_repository = VolumeRepository::new(&config.db_pool);
    tokio::spawn(async move {
        let mut run = CrawlRun::start();
        let danmachi = Danmachi::get_series(&series_repository, &volume_repository);
        if let Err(e) = run.series("danmachi", danmachi).await {
            tracing::error!("Failed to get series danmachi: {:?}", e);
        }
        let aobuta = Aobuta::get_series(&series_repository, &volume_repository);
        if let Err(e) = run.series("aobuta", aobuta).await {
            tracing::error!("Failed to get series aobuta: {:?}", e);
        }
        run.finish();
    });
    (StatusCode::NO_CONTENT).into_response()
}
