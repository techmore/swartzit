use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, MatchedPath, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post as post_method},
};
use chrono::{DateTime, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use tower_http::cors::{Any, CorsLayer};
mod admin;
mod bookmarks;
mod db;
mod imports;
mod invites;
mod media_store;
mod moderation;
mod operations;
mod rating_reviews;
mod views;

static STARTED_AT: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();

#[derive(Debug)]
enum ApiError {
    Unauthorized,
    Forbidden,
    Suspended,
    Missing,
    Invalid(&'static str),
    Storage(String),
    Database(sqlx::Error),
}
impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e)
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Authentication required"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "Administrator access required"),
            Self::Suspended => (
                StatusCode::FORBIDDEN,
                "This account is temporarily suspended",
            ),
            Self::Missing => (StatusCode::NOT_FOUND, "Not found"),
            Self::Invalid(message) => (StatusCode::BAD_REQUEST, message),
            Self::Storage(error) => {
                tracing::error!(%error, "media storage request failed");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Media storage is temporarily unavailable",
                )
            }
            Self::Database(error) => {
                tracing::error!(%error, "database request failed");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Discussions are temporarily unavailable",
                )
            }
        };
        (status, Json(serde_json::json!({"error": message}))).into_response()
    }
}
#[derive(Deserialize, Serialize, FromRow)]
struct Community {
    slug: String,
    name: String,
    description: String,
    post_count: i64,
    /// Whether native app clients (the iPhone app) receive this community.
    app_visible: bool,
}
#[derive(Serialize, FromRow)]
struct Post {
    source: Option<serde_json::Value>,
    content_rating: String,
    content_rating_source: String,
    view_count: i64,
    engaged_view_count: i64,
    deep_view_count: i64,
    id: i64,
    public_id: String,
    title: String,
    body: String,
    created_at: DateTime<Utc>,
    author: String,
    community: String,
    community_name: String,
    comment_count: i64,
    score: i64,
    /// The signed-in viewer's own vote: 1, -1, or None.
    ///
    /// Deliberately not selected by POST_SELECT. The public feed is cached
    /// without viewer state, so this is filled in per request after the cache
    /// lookup. Without it the UI cannot show which vote is active, and the
    /// buttons can neither highlight nor toggle themselves off.
    #[sqlx(default)]
    your_vote: Option<i16>,
    /// Only populated by the private buddies feed.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    liked_by: Option<serde_json::Value>,
    /// Most recent pinned-buddy upvote represented by this feed item.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    liked_at: Option<DateTime<Utc>>,
}
#[derive(Serialize, FromRow)]
struct ArticleSeriesItem {
    public_id: String,
    title: String,
    unit_order: i32,
}
#[derive(Serialize, FromRow)]
struct Comment {
    id: i64,
    parent_id: Option<i64>,
    body: String,
    source: Option<serde_json::Value>,
    author: String,
    created_at: DateTime<Utc>,
}
#[derive(Serialize)]
struct ExportBundle {
    format: &'static str,
    exported_at: DateTime<Utc>,
    communities: Vec<CommunityExport>,
    posts: Vec<PostExport>,
    comments: Vec<CommentExport>,
    media: Vec<ExportMedia>,
}
#[derive(Serialize, FromRow)]
struct CommunityExport {
    slug: String,
    name: String,
    description: String,
}
#[derive(Serialize, FromRow)]
struct PostExport {
    id: i64,
    community: String,
    author: String,
    title: String,
    body: String,
    content_rating: String,
    created_at: DateTime<Utc>,
}
#[derive(Serialize, FromRow)]
struct CommentExport {
    id: i64,
    post_id: i64,
    parent_id: Option<i64>,
    author: String,
    body: String,
    source: Option<serde_json::Value>,
    created_at: DateTime<Utc>,
}
#[derive(Serialize, FromRow)]
struct ExportMedia {
    post_id: i64,
    media_id: i64,
    position: i16,
    content_hash: String,
    media_type: String,
    byte_size: i64,
    magnet_uri: Option<String>,
}
#[derive(Deserialize, Default)]
struct FeedQuery {
    sort: Option<String>,
    community: Option<String>,
    q: Option<String>,
    page: Option<i64>,
    hide_r: Option<bool>,
    hide_x: Option<bool>,
    /// Exact rating selection for a dedicated rated feed: `r`, `x`, or `rx`.
    /// When present, this takes precedence over the exclusion toggles below.
    ratings: Option<String>,
    /// Show only R- and X-rated posts, for readers who want the mature feed
    /// specifically rather than by exclusion. This legacy option includes
    /// both ratings regardless of the default X-hidden setting.
    mature_only: Option<bool>,
    /// `bible` limits the public timeline to Biblical-mode communities.
    scope: Option<String>,
    /// `app` for native app clients: only app-visible communities and only
    /// general-rated posts, whatever else the request asks for.
    client: Option<String>,
    /// `video` or `audio`: only posts that play video (including YouTube
    /// embeds) or audio, for a community's Videos and Audio tabs.
    media: Option<String>,
}
/// Which kind of client is asking. Native apps (`app`) receive a narrower,
/// administrator-chosen slice of the instance; see `communities.app_visible`.
#[derive(Deserialize, Default)]
struct ClientQuery {
    client: Option<String>,
}
fn app_client(client: Option<&str>) -> Result<bool, ApiError> {
    match client {
        None | Some("") | Some("web") => Ok(false),
        Some("app") => Ok(true),
        Some(_) => Err(ApiError::Invalid("Client must be web or app")),
    }
}
impl ClientQuery {
    fn app(&self) -> Result<bool, ApiError> {
        app_client(self.client.as_deref())
    }
}
const FEED_PAGE_SIZE: i64 = 12;
#[derive(Deserialize, Default)]
struct ProfileQuery {
    tab: Option<String>,
}
#[derive(Deserialize)]
struct SignupRequest {
    handle: String,
    password: String,
    #[serde(default)]
    invite: String,
}
#[derive(Serialize)]
struct SignupResponse {
    handle: String,
}
#[derive(Deserialize)]
struct LoginRequest {
    handle: String,
    password: String,
}
#[derive(Serialize)]
struct LoginResponse {
    token: String,
    expires_at: DateTime<Utc>,
}
#[derive(Deserialize)]
struct CreatePostRequest {
    #[serde(default)]
    community: String,
    title: String,
    body: String,
    content_rating: Option<String>,
}
#[derive(Serialize, FromRow)]
struct CreatedPost {
    id: i64,
    public_id: String,
    title: String,
    community: String,
}
#[derive(Deserialize)]
struct CreateCommentRequest {
    body: String,
    parent_id: Option<i64>,
    #[serde(default)]
    source: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct ProfileUpdateRequest {
    display_name: String,
    bio: String,
    avatar_url: Option<String>,
    #[serde(default)]
    projects: Option<Vec<ProfileProjectUpdate>>,
}
#[derive(Deserialize, Clone)]
struct ProfileProjectUpdate {
    name: String,
    url: Option<String>,
    favicon_url: Option<String>,
    github_url: Option<String>,
}
type ValidatedProfileUpdate = (
    String,
    String,
    Option<String>,
    Option<Vec<ProfileProjectUpdate>>,
);
#[derive(Serialize, FromRow)]
struct CreatedComment {
    id: i64,
    post_id: i64,
    parent_id: Option<i64>,
    body: String,
    source: Option<serde_json::Value>,
    author: String,
}
#[derive(Deserialize)]
struct VoteRequest {
    value: i16,
}
#[derive(Serialize)]
struct VoteResponse {
    post_id: i64,
    score: i64,
    your_vote: Option<i16>,
}
#[derive(Deserialize)]
struct DrawThingsFeedbackRequest {
    overall: i16,
    prompt_match: Option<i16>,
    natural_color: Option<i16>,
    realism: Option<i16>,
    likeness: Option<i16>,
    composition: Option<i16>,
    detail: Option<i16>,
}
#[derive(Serialize, FromRow)]
struct DrawThingsFeedbackMine {
    overall: i16,
    prompt_match: Option<i16>,
    natural_color: Option<i16>,
    realism: Option<i16>,
    likeness: Option<i16>,
    composition: Option<i16>,
    detail: Option<i16>,
}
#[derive(Serialize, FromRow)]
struct CurrentUser {
    handle: String,
    is_admin: bool,
    avatar_url: Option<String>,
}
#[derive(Serialize)]
struct AdminOverview {
    runtime: operations::Snapshot,
    started_at: DateTime<Utc>,
    users: i64,
    active_sessions: i64,
    communities: i64,
    posts: i64,
    comments: i64,
    open_reports: i64,
    media_assets: i64,
    database_size_bytes: i64,
    log_entries: i64,
    pending_moderation: i64,
}
#[derive(Deserialize)]
struct CreateCommunityRequest {
    slug: String,
    name: String,
    description: Option<String>,
}
#[derive(Serialize)]
struct SubscriptionResponse {
    community: String,
    subscribed: bool,
}
#[derive(Serialize, FromRow)]
struct Buddy {
    handle: String,
    display_name: Option<String>,
    avatar_url: Option<String>,
    pinned: bool,
    followed_at: DateTime<Utc>,
}
#[derive(Serialize)]
struct BuddyResponse {
    handle: String,
    following: bool,
    pinned: bool,
}
#[derive(Deserialize)]
struct BuddyPinRequest {
    pinned: bool,
}
#[derive(Serialize, FromRow)]
struct LikeShareFollower {
    handle: String,
    display_name: Option<String>,
    selected: bool,
}
#[derive(Deserialize)]
struct LikeSharingRequest {
    visibility: String,
    non_rated_only: bool,
}
#[derive(Deserialize)]
struct PostPreferencesRequest {
    copy_link_after_post: bool,
}
#[derive(Deserialize)]
struct XAuthorSubscriptionRequest {
    handle: String,
}
#[derive(Serialize)]
struct XAuthorSubscriptionResponse {
    handle: String,
    following: bool,
}
#[derive(Deserialize)]
struct ReportRequest {
    reason: String,
    post_id: Option<i64>,
    comment_id: Option<i64>,
}
#[derive(Serialize, FromRow)]
struct ReportResponse {
    id: i64,
    reason: String,
}
#[derive(Deserialize)]
struct RegisterMediaRequest {
    content_hash: String,
    media_type: String,
    byte_size: i64,
    magnet_uri: Option<String>,
}
#[derive(Serialize, FromRow)]
struct MediaAsset {
    id: i64,
    content_hash: String,
    media_type: String,
    byte_size: i64,
    magnet_uri: Option<String>,
}
#[derive(FromRow)]
struct MediaServeRow {
    content_hash: String,
    content_bytes: Option<Vec<u8>>,
    byte_size: i64,
    mime_type: Option<String>,
    content_type: String,
    storage_backend: String,
    object_key: Option<String>,
    status: String,
    variants: serde_json::Value,
}
#[derive(FromRow)]
struct MediaOverviewRow {
    id: i64,
    content_hash: String,
    media_type: String,
    byte_size: i64,
    magnet_uri: Option<String>,
    mime_type: String,
    storage_backend: String,
    variants: serde_json::Value,
}
#[derive(Deserialize)]
struct AttachMediaRequest {
    media_id: i64,
    position: Option<i16>,
}
impl FeedQuery {
    fn validate(&self) -> Result<i64, ApiError> {
        if self.q.as_ref().is_some_and(|q| q.len() > 200) {
            return Err(ApiError::Invalid("Search must be at most 200 bytes"));
        }
        if self
            .ratings
            .as_deref()
            .is_some_and(|ratings| !matches!(ratings, "r" | "x" | "rx"))
        {
            return Err(ApiError::Invalid("Ratings must be r, x, or rx"));
        }
        let page = self.page.unwrap_or(1);
        if !(1..=10000).contains(&page) {
            return Err(ApiError::Invalid("Page must be between 1 and 10000"));
        }
        Ok((page - 1) * FEED_PAGE_SIZE)
    }

    fn hide_r(&self) -> bool {
        self.hide_r.unwrap_or(true)
    }

    fn hide_x(&self) -> bool {
        // Keep explicit opt-in (`hide_x=false`) available while making every
        // feed/API request safe by default.
        self.hide_x.unwrap_or(true)
    }

    fn mature_only(&self) -> bool {
        self.mature_only.unwrap_or(false)
    }
}
// Translate the public search box syntax into bounded FTS5 input. A leading
// internal ! marks an exclusions-only search for the CASE predicate below.
fn fts_query(input: &str) -> String {
    if input.trim().is_empty() {
        return String::new();
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut phrase = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                phrase = true;
            }
            ch if ch.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push((std::mem::take(&mut current), phrase));
                    phrase = false;
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push((current, phrase));
    }
    let quote = |value: &str| format!("\"{}\"", value.replace('"', "\"\""));
    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    let mut excluded = Vec::new();
    for (token, phrase) in tokens {
        if token == "OR" && !phrase && !groups.last().is_some_and(Vec::is_empty) {
            groups.push(Vec::new());
        } else if let Some(term) = token.strip_prefix('-').filter(|value| !value.is_empty()) {
            excluded.push(quote(term));
        } else if !token.is_empty() {
            groups.last_mut().unwrap().push(quote(&token));
        }
    }
    let included = groups
        .into_iter()
        .filter(|group| !group.is_empty())
        .map(|group| format!("({})", group.join(" AND ")))
        .collect::<Vec<_>>()
        .join(" OR ");
    let excluded = excluded.join(" OR ");
    match (included.is_empty(), excluded.is_empty()) {
        (true, false) => format!("!{excluded}"),
        (false, false) => format!("({included}) NOT ({excluded})"),
        (false, true) => included,
        // Input made only of quotes still must be a valid, nonmatching query.
        (true, true) => quote(input),
    }
}

const POST_SELECT: &str = "SELECT (SELECT json_object('post_id',e.post_id, 'provider',e.provider, 'source_url',e.source_url, 'source_author',e.source_author, 'published_at',e.published_at, 'observed_at',e.observed_at, 'source_views',e.source_views, 'source_likes',e.source_likes, 'source_reposts',e.source_reposts, 'source_replies',e.source_replies, 'media',json(e.media), 'attribution',e.attribution, 'profile_image_url',e.profile_image_url, 'profile_image_cached_at',e.profile_image_cached_at, 'profile_url',e.profile_url, 'profile_display_name',e.profile_display_name, 'profile_bio',e.profile_bio, 'profile_followers',e.profile_followers, 'profile_following',e.profile_following, 'profile_verified',json(CASE WHEN e.profile_verified IS NULL THEN NULL WHEN e.profile_verified THEN 'true' ELSE 'false' END), 'source_comments',json(e.source_comments), 'generation_config',json(e.generation_config)) FROM external_posts e WHERE e.post_id=p.id) AS source, p.content_rating, p.content_rating_source, COALESCE(ps.view_count, p.view_count) AS view_count, COALESCE(ps.engaged_view_count, p.engaged_view_count) AS engaged_view_count, COALESCE(ps.deep_view_count, p.deep_view_count) AS deep_view_count, p.id, p.public_id, p.title, p.body, p.created_at, a.handle AS author, c.slug AS community, c.name AS community_name, COALESCE(ps.comment_count, 0) AS comment_count, COALESCE(ps.score, 0) AS score FROM posts p JOIN authors a ON a.id = p.author_id JOIN communities c ON c.id = p.community_id LEFT JOIN post_stats ps ON ps.post_id = p.id";

fn validate_content_rating(value: Option<&str>) -> Result<String, ApiError> {
    let rating = value.unwrap_or("general").trim().to_ascii_lowercase();
    if !matches!(rating.as_str(), "general" | "r" | "x") {
        return Err(ApiError::Invalid("Content rating must be General, R, or X"));
    }
    Ok(rating)
}

fn normalize_community_slug(raw: &str) -> String {
    let slug = raw.trim().to_ascii_lowercase();
    if slug.is_empty() {
        "general".to_owned()
    } else {
        slug
    }
}

fn is_draw_things_source(source: &Option<serde_json::Value>) -> bool {
    source
        .as_ref()
        .and_then(|value| value.get("generation_config"))
        .and_then(|value| value.get("provider"))
        .and_then(serde_json::Value::as_str)
        == Some("draw_things")
}

async fn draw_things_feedback_summary(
    db: &SqlitePool,
    post_id: i64,
) -> Result<serde_json::Value, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT json_object(
           'responses', count(*),
           'overall', round(avg(overall), 2),
           'prompt_match', round(avg(prompt_match), 2),
           'natural_color', round(avg(natural_color), 2),
           'realism', round(avg(realism), 2),
           'likeness', round(avg(likeness), 2),
           'composition', round(avg(composition), 2),
           'detail', round(avg(detail), 2)
         )
         FROM draw_things_feedback
         WHERE post_id = ?1",
    )
    .bind(post_id)
    .fetch_one(db)
    .await?)
}

async fn require_draw_things_post(db: &SqlitePool, post_id: i64) -> Result<(), ApiError> {
    let available: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1
           FROM posts p
           JOIN external_posts e ON e.post_id = p.id
           WHERE p.id = ?1
             AND p.moderation_status = 'approved'
             AND e.provider = 'runner'
             AND e.generation_config->>'provider' = 'draw_things'
         )",
    )
    .bind(post_id)
    .fetch_one(db)
    .await?;
    if available {
        Ok(())
    } else {
        Err(ApiError::Missing)
    }
}

fn validate_draw_things_feedback(input: &DrawThingsFeedbackRequest) -> Result<(), ApiError> {
    if !(1..=5).contains(&input.overall) {
        return Err(ApiError::Invalid(
            "Overall feedback must be between 1 and 5",
        ));
    }
    for (value, label) in [
        (input.prompt_match, "Prompt-match feedback"),
        (input.natural_color, "Natural-color feedback"),
        (input.realism, "Realism feedback"),
        (input.likeness, "Likeness feedback"),
        (input.composition, "Composition feedback"),
        (input.detail, "Detail feedback"),
    ] {
        if value.is_some_and(|score| !(1..=5).contains(&score)) {
            return Err(ApiError::Invalid(label));
        }
    }
    Ok(())
}

async fn draw_things_feedback_get(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(post_id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    require_draw_things_post(&db, post_id).await?;
    let mine: Option<DrawThingsFeedbackMine> = sqlx::query_as(
        "SELECT overall, prompt_match, natural_color, realism, likeness, composition, detail
         FROM draw_things_feedback
         WHERE post_id = ?1 AND author_id = ?2",
    )
    .bind(post_id)
    .bind(author_id)
    .fetch_optional(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "summary": draw_things_feedback_summary(&db, post_id).await?,
        "mine": mine
    })))
}

async fn draw_things_feedback_submit(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(post_id): Path<i64>,
    Json(input): Json<DrawThingsFeedbackRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    validate_draw_things_feedback(&input)?;
    require_draw_things_post(&db, post_id).await?;
    sqlx::query(
        "INSERT INTO draw_things_feedback(
           post_id, author_id, overall, prompt_match, natural_color, realism,
           likeness, composition, detail
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT (post_id, author_id) DO UPDATE SET
           overall = EXCLUDED.overall,
           prompt_match = EXCLUDED.prompt_match,
           natural_color = EXCLUDED.natural_color,
           realism = EXCLUDED.realism,
           likeness = EXCLUDED.likeness,
           composition = EXCLUDED.composition,
           detail = EXCLUDED.detail,
           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(post_id)
    .bind(author_id)
    .bind(input.overall)
    .bind(input.prompt_match)
    .bind(input.natural_color)
    .bind(input.realism)
    .bind(input.likeness)
    .bind(input.composition)
    .bind(input.detail)
    .execute(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "summary": draw_things_feedback_summary(&db, post_id).await?,
        "message": "Your Draw Things feedback was saved."
    })))
}

async fn profile_image(Path(id): Path<i64>) -> Result<Response, ApiError> {
    if id <= 0 {
        return Err(ApiError::Missing);
    }
    let root =
        std::env::var("PROFILE_IMAGE_CACHE_DIR").unwrap_or_else(|_| ".local/profile-cache".into());
    let base = std::path::PathBuf::from(root);
    for (ext, mime) in [
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("png", "image/png"),
        ("webp", "image/webp"),
        ("gif", "image/gif"),
    ] {
        let path = base.join(format!("{id}.{ext}"));
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", mime)
                .header("cache-control", "public, max-age=86400")
                .body(Body::from(bytes))
                .map_err(|_| ApiError::Missing)
                .unwrap());
        }
    }
    Err(ApiError::Missing)
}
async fn runner_media(
    State(db): State<SqlitePool>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    serve_media(db, id, "original").await
}

async fn runner_media_variant(
    State(db): State<SqlitePool>,
    Path((id, variant)): Path<(i64, String)>,
) -> Result<Response, ApiError> {
    serve_media(db, id, &variant).await
}

async fn serve_media(db: SqlitePool, id: i64, variant: &str) -> Result<Response, ApiError> {
    if id <= 0 {
        return Err(ApiError::Missing);
    }
    if !matches!(variant, "original" | "thumbnail") {
        return Err(ApiError::Missing);
    }
    let row: Option<MediaServeRow> = sqlx::query_as(
        "SELECT content_hash, content_bytes, byte_size, mime_type, content_type,
                storage_backend, object_key, status, variants
         FROM media_assets WHERE id=?1",
    )
    .bind(id)
    .fetch_optional(&db)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::Missing);
    };
    if row.status == "deleted" {
        return Err(ApiError::Missing);
    }
    let metadata = media_store::variant_metadata(&row.variants, variant).unwrap_or_else(|| {
        media_store::StoredVariant {
            variant: variant.to_owned(),
            object_key: if variant == "original" {
                row.object_key.clone().unwrap_or_default()
            } else {
                String::new()
            },
            byte_size: row.byte_size.max(0) as u64,
            mime_type: row
                .mime_type
                .clone()
                .unwrap_or_else(|| row.content_type.clone()),
            checksum: if variant == "original" {
                row.content_hash.clone()
            } else {
                String::new()
            },
            external_url: None,
        }
    });
    if variant == "thumbnail" && metadata.object_key.is_empty() {
        return Err(ApiError::Missing);
    }
    let config = media_store::load_config(&db)
        .await
        .map_err(ApiError::Storage)?;
    let secondaries: Vec<(String, String)> = sqlx::query_as(
        "SELECT provider, object_key
         FROM media_replicas
         WHERE media_id = ?1 AND role IN ('secondary', 'backup')
           AND variant = ?2 AND state = 'ready' AND object_key IS NOT NULL
         ORDER BY CASE role WHEN 'secondary' THEN 0 ELSE 1 END,
                  last_verified_at DESC NULLS LAST, id DESC",
    )
    .bind(id)
    .bind(variant)
    .fetch_all(&db)
    .await?;
    let bytes = media_store::read_variant(
        &config,
        media_store::VariantRead {
            hash: &row.content_hash,
            provider: &row.storage_backend,
            key: (!metadata.object_key.is_empty()).then_some(metadata.object_key.as_str()),
            variant,
            legacy_bytes: row.content_bytes.as_deref(),
            expected_checksum: (!metadata.checksum.is_empty())
                .then_some(metadata.checksum.as_str()),
            secondaries: secondaries
                .iter()
                .map(|(provider, key)| (provider.as_str(), key.as_str()))
                .collect(),
        },
    )
    .await
    .map_err(ApiError::Storage)?;
    if !metadata.checksum.is_empty() && media_store::checksum(&bytes) != metadata.checksum {
        return Err(ApiError::Storage(format!(
            "checksum verification failed for media {} {}",
            id, variant
        )));
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", metadata.mime_type)
        .header("cache-control", "public, max-age=31536000, immutable")
        .header("etag", format!("\"{}\"", metadata.checksum))
        .body(Body::from(bytes))
        .map_err(|_| ApiError::Missing)
        .unwrap())
}
async fn health(State(db): State<SqlitePool>) -> Result<Json<serde_json::Value>, ApiError> {
    operations::timed_query("health", sqlx::query("SELECT 1").execute(&db)).await?;
    let started_at = STARTED_AT.get().copied().unwrap_or_else(Utc::now);
    let uptime_seconds = Utc::now()
        .signed_duration_since(started_at)
        .num_seconds()
        .max(0);
    Ok(Json(serde_json::json!({
        "status": "ok",
        "started_at": started_at,
        "uptime_seconds": uptime_seconds
    })))
}
async fn ready(State(db): State<SqlitePool>) -> Result<Json<serde_json::Value>, ApiError> {
    operations::timed_query("readiness", sqlx::query("SELECT 1").execute(&db)).await?;
    Ok(Json(serde_json::json!({"status": "ready"})))
}
fn uptime_pulse_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("SWARTZIT_PULSE_FILE") {
        return path.into();
    }
    if let Ok(path) = std::env::var("SWARTZIT_STATE_DIR") {
        return std::path::PathBuf::from(path).join("uptime-pulse.json");
    }
    if let Ok(path) = std::env::var("SWARTZIT_DATA_DIR") {
        return std::path::PathBuf::from(path).join("uptime-pulse.json");
    }
    std::path::PathBuf::from(".local/uptime-pulse.json")
}

async fn instance_module_enabled(db: &SqlitePool, module_key: &str) -> Result<bool, ApiError> {
    Ok(
        sqlx::query_scalar::<_, bool>("SELECT enabled FROM instance_modules WHERE module_key = ?1")
            .bind(module_key)
            .fetch_optional(db)
            .await?
            .unwrap_or(true),
    )
}

async fn log_event(db: &SqlitePool, level: &str, event: &str, detail: serde_json::Value) {
    if let Err(error) =
        sqlx::query("INSERT INTO system_logs (level, event, detail) VALUES (?1, ?2, ?3) ON CONFLICT (slot) DO UPDATE SET id = EXCLUDED.id, level = EXCLUDED.level, event = EXCLUDED.event, detail = EXCLUDED.detail, created_at = EXCLUDED.created_at")
            .bind(level)
            .bind(event)
            .bind(detail)
            .execute(db)
            .await
    {
        tracing::warn!(%error, "could not write system log");
    }
}
/// Hashes a password with the Argon2id defaults and returns the PHC string that
/// is stored in `authors.password_hash`. The salt is generated by the hasher.
fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())?
        .to_string())
}

/// Verifies a password against a stored PHC string. Hashes written by earlier
/// argon2 releases stay valid because the PHC format and the Argon2id
/// parameters are unchanged; see the regression test below.
fn verify_password(password: &str, stored_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

async fn nodeinfo() -> Json<serde_json::Value> {
    Json(
        serde_json::json!({"version":"2.0","software":{"name":"swartzit","version":env!("CARGO_PKG_VERSION")},"protocols":[],"usage":{"users":{"total":null},"localPosts":null},"openRegistrations":true}),
    )
}
#[derive(Deserialize)]
struct DeleteAccountRequest {
    password: String,
}
/// Lets a person delete their own account (required of apps that offer sign
/// up). The row stays so that comment threads and moderation history remain
/// consistent, but every personal detail goes: the handle becomes
/// `deleted-<id>` (unclaimable, since sign-up rejects hyphens), the password
/// is removed so nobody can sign in, their posts are withdrawn, their
/// comments are blanked, and their sessions, votes, bookmarks, follows and
/// other preferences are deleted. Administrators must be demoted first.
async fn delete_account(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<DeleteAccountRequest>,
) -> Result<StatusCode, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT password_hash, is_admin FROM authors WHERE id = ?1 AND password_hash IS NOT NULL AND deleted_at IS NULL",
    )
    .bind(author_id)
    .fetch_optional(&db)
    .await?;
    let Some((password_hash, is_admin)) = row else {
        return Err(ApiError::Unauthorized);
    };
    if !verify_password(&input.password, &password_hash) {
        return Err(ApiError::Invalid("That password is not correct"));
    }
    if is_admin {
        return Err(ApiError::Invalid(
            "Administrator accounts cannot be deleted here. Remove admin access first.",
        ));
    }
    let mut tx = db.begin().await?;
    for sql in [
        "DELETE FROM sessions WHERE author_id = ?1",
        "DELETE FROM post_votes WHERE author_id = ?1",
        "DELETE FROM bookmarks WHERE author_id = ?1",
        "DELETE FROM bookmark_folders WHERE author_id = ?1",
        "DELETE FROM community_subscriptions WHERE author_id = ?1",
        "DELETE FROM buddy_follows WHERE follower_id = ?1 OR followed_id = ?1",
        "DELETE FROM x_author_subscriptions WHERE author_id = ?1",
        "DELETE FROM author_pinned_posts WHERE author_id = ?1",
        "DELETE FROM author_post_preferences WHERE author_id = ?1",
        "DELETE FROM author_like_privacy WHERE author_id = ?1",
        "DELETE FROM author_like_share_recipients WHERE author_id = ?1 OR recipient_id = ?1",
        "DELETE FROM author_projects WHERE author_id = ?1",
        "DELETE FROM draw_things_feedback WHERE author_id = ?1",
        "DELETE FROM reports WHERE reporter_id = ?1 AND resolved_at IS NULL",
        "UPDATE posts SET moderation_status = 'rejected' WHERE author_id = ?1",
        "UPDATE comments SET body = '[deleted]', source = NULL WHERE author_id = ?1",
        "UPDATE authors SET handle = 'deleted-' || id, password_hash = NULL, display_name = '', bio = '', avatar_url = NULL, suspension_reason = '', profile_updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1",
    ] {
        sqlx::query(sql).bind(author_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    operations::clear_public_cache();
    log_event(
        &db,
        "info",
        "account.deleted",
        serde_json::json!({"author_id": author_id}),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
async fn signup(
    State(db): State<SqlitePool>,
    Json(input): Json<SignupRequest>,
) -> Result<(StatusCode, Json<SignupResponse>), ApiError> {
    invites::check(&db, &input.invite).await?;
    let handle = input.handle.trim().to_ascii_lowercase();
    if !(3..=32).contains(&handle.len())
        || !handle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ApiError::Invalid(
            "Handle must be 3-32 lowercase letters, numbers, or underscores",
        ));
    }
    if input.password.len() < 12 || input.password.len() > 256 {
        return Err(ApiError::Invalid(
            "Password must be between 12 and 256 characters",
        ));
    }
    let hash = hash_password(&input.password)
        .map_err(|_| ApiError::Invalid("Could not create account"))?;
    invites::redeem(&db, &input.invite, &handle, &hash).await?;
    log_event(
        &db,
        "info",
        "account.created",
        serde_json::json!({"handle": handle}),
    )
    .await;
    Ok((StatusCode::CREATED, Json(SignupResponse { handle })))
}
async fn login(
    State(db): State<SqlitePool>,
    Json(input): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    let handle = input.handle.trim().to_ascii_lowercase();
    let hash: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, password_hash FROM authors WHERE handle = ?1 AND password_hash IS NOT NULL",
    )
    .bind(&handle)
    .fetch_optional(&db)
    .await?;
    let Some((author_id, password_hash)) = hash else {
        return Err(ApiError::Invalid("Invalid handle or password"));
    };
    if !verify_password(&input.password, &password_hash) {
        return Err(ApiError::Invalid("Invalid handle or password"));
    }
    let mut token_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    let token_hash = Sha256::digest(token.as_bytes()).to_vec();
    let expires_at = Utc::now() + chrono::Duration::days(30);
    sqlx::query("INSERT INTO sessions (token_hash, author_id, expires_at) VALUES (?1, ?2, ?3)")
        .bind(token_hash)
        .bind(author_id)
        .bind(expires_at)
        .execute(&db)
        .await?;
    Ok(Json(LoginResponse { token, expires_at }))
}
async fn authenticated_author(headers: &HeaderMap, db: &SqlitePool) -> Result<i64, ApiError> {
    let value = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(token) = value.strip_prefix("Bearer ") else {
        return Err(ApiError::Unauthorized);
    };
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::Unauthorized);
    }
    let token_hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query_scalar(
        "SELECT author_id FROM sessions WHERE token_hash = ?1 AND julianday(expires_at) > julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
    )
    .bind(token_hash)
    .fetch_optional(db)
    .await?
    .ok_or(ApiError::Unauthorized)
}

async fn active_author(headers: &HeaderMap, db: &SqlitePool) -> Result<i64, ApiError> {
    let author_id = authenticated_author(headers, db).await?;
    let suspended_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT suspended_until FROM authors WHERE id = ?1")
            .bind(author_id)
            .fetch_one(db)
            .await?;
    if suspended_until.is_some_and(|until| until > Utc::now()) {
        return Err(ApiError::Suspended);
    }
    Ok(author_id)
}

async fn analyze_user_content(
    db: &SqlitePool,
    author_id: i64,
    text: &str,
) -> Result<moderation::Analysis, ApiError> {
    let mut result = moderation::analyze(text);
    let recent: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM (
           SELECT body, created_at FROM posts WHERE author_id = ?1 AND julianday(created_at) > julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-10 minutes'))
           UNION ALL
           SELECT body, created_at FROM comments WHERE author_id = ?1 AND julianday(created_at) > julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-10 minutes'))
         ) recent ORDER BY created_at DESC LIMIT 50",
    )
    .bind(author_id)
    .fetch_all(db)
    .await?;
    if recent.len() >= 5 {
        result.add_flag("spam", "medium", "spam.burst");
    }
    let key = moderation::comparison_key(text);
    if key.len() >= 20
        && recent
            .iter()
            .any(|previous| moderation::comparison_key(previous) == key)
    {
        result.add_flag("spam", "medium", "spam.repeated_text");
    }
    Ok(result)
}

fn flags_json(analysis: &moderation::Analysis) -> serde_json::Value {
    serde_json::to_value(&analysis.flags).unwrap_or_else(|_| serde_json::json!([]))
}

fn validate_profile_update(
    input: ProfileUpdateRequest,
) -> Result<ValidatedProfileUpdate, ApiError> {
    let display_name = input.display_name.trim().to_owned();
    let bio = input.bio.trim().to_owned();
    let avatar_url = input.avatar_url.as_deref().unwrap_or("").trim().to_owned();
    if display_name.chars().count() > 80 || bio.chars().count() > 2000 {
        return Err(ApiError::Invalid(
            "Display name or bio is outside the allowed length",
        ));
    }
    let avatar_url = if avatar_url.is_empty() {
        None
    } else {
        let parsed = url::Url::parse(&avatar_url)
            .map_err(|_| ApiError::Invalid("Avatar URL must be a valid HTTPS URL"))?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.port().is_some()
            || avatar_url.len() > 2048
        {
            return Err(ApiError::Invalid(
                "Avatar URL must use HTTPS without credentials or a custom port",
            ));
        }
        Some(avatar_url)
    };
    let projects = input
        .projects
        .map(|projects| {
            projects
                .into_iter()
                .map(|mut project| {
                    project.name = project.name.trim().to_owned();
                    if project.name.is_empty() || project.name.chars().count() > 80 {
                        return Err(ApiError::Invalid(
                            "Project names must be between 1 and 80 characters",
                        ));
                    }
                    project.url = validate_profile_link(project.url, "Project URL")?;
                    project.favicon_url =
                        validate_profile_link(project.favicon_url, "Project icon URL")?;
                    project.github_url = validate_github_link(project.github_url)?;
                    Ok(project)
                })
                .collect::<Result<Vec<_>, ApiError>>()
        })
        .transpose()?;
    if projects.as_ref().is_some_and(|items| items.len() > 30) {
        return Err(ApiError::Invalid("A profile can list up to 30 projects"));
    }
    Ok((display_name, bio, avatar_url, projects))
}

fn validate_profile_link(
    value: Option<String>,
    label: &'static str,
) -> Result<Option<String>, ApiError> {
    let Some(value) = value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let parsed = url::Url::parse(&value).map_err(|_| ApiError::Invalid(label))?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || value.len() > 2048
    {
        return Err(ApiError::Invalid(label));
    }
    Ok(Some(value))
}

fn validate_github_link(value: Option<String>) -> Result<Option<String>, ApiError> {
    let value = validate_profile_link(value, "GitHub URL must be a valid HTTPS URL")?;
    let Some(url) = &value else {
        return Ok(value);
    };
    if url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .as_deref()
        != Some("github.com")
    {
        return Err(ApiError::Invalid("GitHub URL must point to github.com"));
    }
    Ok(value)
}

async fn me(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<CurrentUser>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let user = sqlx::query_as::<_, CurrentUser>(
        "SELECT handle, is_admin, avatar_url FROM authors WHERE id = ?1",
    )
    .bind(author_id)
    .fetch_optional(&db)
    .await?
    .ok_or(ApiError::Unauthorized)?;
    Ok(Json(user))
}

async fn profile_payload(
    db: &SqlitePool,
    handle: &str,
    tab: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    let profile = operations::timed_query(
        "profile.summary",
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT json_object('handle',t.handle,'display_name',t.display_name,'bio',t.bio,'avatar_url',t.avatar_url,'projects',json(t.projects),'joined_at',t.joined_at,'post_count',t.post_count,'comment_count',t.comment_count,'media_count',t.media_count,'pinned_post_id',t.pinned_post_id) FROM (
               SELECT a.handle,
                      NULLIF(a.display_name, '') AS display_name,
                      NULLIF(a.bio, '') AS bio,
                      a.avatar_url,
                      COALESCE((SELECT json_group_array(json_object(
                        'name', ap.name, 'url', ap.url, 'favicon_url', ap.favicon_url,
                        'github_url', ap.github_url
                      ) ORDER BY ap.sort_order, ap.id) FROM author_projects ap WHERE ap.author_id = a.id), '[]') AS projects,
                      a.created_at AS joined_at,
                      (SELECT count(*) FROM posts p WHERE p.author_id = a.id AND p.moderation_status = 'approved') AS post_count,
                  (SELECT count(*)
                   FROM comments cm
                   JOIN posts p ON p.id = cm.post_id
                   WHERE cm.author_id = a.id
                     AND cm.moderation_status = 'approved'
                     AND p.moderation_status = 'approved') AS comment_count,
                      (SELECT count(*)
                   FROM posts p
                   JOIN external_posts e ON e.post_id = p.id
                   WHERE p.author_id = a.id
                     AND p.moderation_status = 'approved'
                     AND json_type(e.media) = 'array'
                     AND json_array_length(e.media) > 0) AS media_count,
                      (SELECT p.public_id
                       FROM author_pinned_posts pin
                       JOIN posts p ON p.id = pin.post_id
                       WHERE pin.author_id = a.id
                         AND p.moderation_status = 'approved') AS pinned_post_id
               FROM authors a
               WHERE a.handle = ?1
             ) t",
        )
        .bind(handle)
        .fetch_optional(db),
    )
    .await?
    .ok_or(ApiError::Missing)?;

    let selected = tab.unwrap_or("all");
    let mut activity: Vec<serde_json::Value> = Vec::new();
    let mut posts: Vec<serde_json::Value> = Vec::new();
    let mut replies: Vec<serde_json::Value> = Vec::new();
    let mut media: Vec<serde_json::Value> = Vec::new();
    if matches!(selected, "all" | "activity") {
        activity = operations::timed_query(
            "profile.activity",
            sqlx::query_scalar(
                "SELECT json_object('kind',activity.kind,'public_id',activity.public_id,'title',activity.title,'body',activity.body,'created_at',activity.created_at,'community',activity.community) FROM (
                   SELECT kind, public_id, title, body, created_at, community FROM (
                     SELECT 'post' AS kind, p.public_id, p.title, p.body, p.created_at, c.slug AS community
                     FROM posts p
                     JOIN communities c ON c.id = p.community_id
                     JOIN authors a ON a.id = p.author_id
                     WHERE a.handle = ?1 AND p.moderation_status = 'approved'
                     UNION ALL
                     SELECT 'comment' AS kind, p.public_id, NULL AS title, cm.body, cm.created_at, c.slug AS community
                     FROM comments cm
                     JOIN posts p ON p.id = cm.post_id
                     JOIN communities c ON c.id = p.community_id
                     JOIN authors a ON a.id = cm.author_id
                     WHERE a.handle = ?1 AND cm.moderation_status = 'approved' AND p.moderation_status = 'approved'
                   ) activity
                   ORDER BY created_at DESC
                   LIMIT 20
                 ) activity",
            )
            .bind(handle)
            .fetch_all(db),
        )
        .await?;
    }
    if matches!(selected, "all" | "posts") {
        posts = operations::timed_query(
            "profile.posts",
            sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT json_object('public_id',t.public_id,'title',t.title,'body',t.body,'created_at',t.created_at,'community',t.community,'comment_count',t.comment_count,'score',t.score,'pinned',json(CASE WHEN t.pinned THEN 'true' ELSE 'false' END),'source',json(t.source)) FROM (
                   SELECT p.public_id,
                          p.title,
                          p.body,
                          p.created_at,
                          c.slug AS community,
                          COALESCE(ps.comment_count, 0) AS comment_count,
                          COALESCE(ps.score, 0) AS score,
                          (pin.post_id IS NOT NULL) AS pinned,
                          (SELECT json_object('post_id',e.post_id, 'provider',e.provider, 'source_url',e.source_url, 'source_author',e.source_author, 'published_at',e.published_at, 'observed_at',e.observed_at, 'source_views',e.source_views, 'source_likes',e.source_likes, 'source_reposts',e.source_reposts, 'source_replies',e.source_replies, 'media',json(e.media), 'attribution',e.attribution, 'profile_image_url',e.profile_image_url, 'profile_image_cached_at',e.profile_image_cached_at, 'profile_url',e.profile_url, 'profile_display_name',e.profile_display_name, 'profile_bio',e.profile_bio, 'profile_followers',e.profile_followers, 'profile_following',e.profile_following, 'profile_verified',json(CASE WHEN e.profile_verified IS NULL THEN NULL WHEN e.profile_verified THEN 'true' ELSE 'false' END), 'source_comments',json(e.source_comments), 'generation_config',json(e.generation_config)) FROM external_posts e WHERE e.post_id = p.id) AS source
                   FROM posts p
                   JOIN communities c ON c.id = p.community_id
                   JOIN authors a ON a.id = p.author_id
                   LEFT JOIN post_stats ps ON ps.post_id = p.id
                   LEFT JOIN author_pinned_posts pin ON pin.post_id = p.id
                   WHERE a.handle = ?1 AND p.moderation_status = 'approved'
                   ORDER BY (pin.post_id IS NOT NULL) DESC, p.created_at DESC, p.id DESC
                   LIMIT 50
                 ) t",
            )
            .bind(handle)
            .fetch_all(db),
        )
        .await?;
    }
    if matches!(selected, "all" | "replies") {
        replies = operations::timed_query(
            "profile.replies",
            sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT json_object('id',t.id,'body',t.body,'created_at',t.created_at,'post_public_id',t.post_public_id,'post_title',t.post_title,'community',t.community) FROM (
                   SELECT cm.id,
                          cm.body,
                          cm.created_at,
                          p.public_id AS post_public_id,
                          p.title AS post_title,
                          c.slug AS community
                   FROM comments cm
                   JOIN posts p ON p.id = cm.post_id
                   JOIN communities c ON c.id = p.community_id
                   JOIN authors a ON a.id = cm.author_id
                   WHERE a.handle = ?1
                     AND cm.moderation_status = 'approved'
                     AND p.moderation_status = 'approved'
                   ORDER BY cm.created_at DESC, cm.id DESC
                   LIMIT 50
                 ) t",
            )
            .bind(handle)
            .fetch_all(db),
        )
        .await?;
    }
    if matches!(selected, "all" | "media") {
        media = operations::timed_query(
            "profile.media",
            sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT json_object('public_id',t.public_id,'title',t.title,'created_at',t.created_at,'community',t.community,'pinned',json(CASE WHEN t.pinned THEN 'true' ELSE 'false' END),'source',json(t.source)) FROM (
                   SELECT p.public_id,
                          p.title,
                          p.created_at,
                          c.slug AS community,
                          (pin.post_id IS NOT NULL) AS pinned,
                          (SELECT json_object('post_id',e.post_id, 'provider',e.provider, 'source_url',e.source_url, 'source_author',e.source_author, 'published_at',e.published_at, 'observed_at',e.observed_at, 'source_views',e.source_views, 'source_likes',e.source_likes, 'source_reposts',e.source_reposts, 'source_replies',e.source_replies, 'media',json(e.media), 'attribution',e.attribution, 'profile_image_url',e.profile_image_url, 'profile_image_cached_at',e.profile_image_cached_at, 'profile_url',e.profile_url, 'profile_display_name',e.profile_display_name, 'profile_bio',e.profile_bio, 'profile_followers',e.profile_followers, 'profile_following',e.profile_following, 'profile_verified',json(CASE WHEN e.profile_verified IS NULL THEN NULL WHEN e.profile_verified THEN 'true' ELSE 'false' END), 'source_comments',json(e.source_comments), 'generation_config',json(e.generation_config)) FROM external_posts e WHERE e.post_id = p.id) AS source
                   FROM posts p
                   JOIN communities c ON c.id = p.community_id
                   JOIN authors a ON a.id = p.author_id
                   LEFT JOIN author_pinned_posts pin ON pin.post_id = p.id
                   WHERE a.handle = ?1
                     AND p.moderation_status = 'approved'
                     AND EXISTS (
                       SELECT 1
                       FROM external_posts e
                       WHERE e.post_id = p.id
                         AND json_type(e.media) = 'array'
                         AND json_array_length(e.media) > 0
                     )
                   ORDER BY (pin.post_id IS NOT NULL) DESC, p.created_at DESC, p.id DESC
                   LIMIT 50
                 ) t",
            )
            .bind(handle)
            .fetch_all(db),
        )
        .await?;
    }
    Ok(serde_json::json!({
        "profile": profile,
        "activity": activity,
        "posts": posts,
        "replies": replies,
        "media": media
    }))
}

async fn user_profile(
    State(db): State<SqlitePool>,
    Path(handle): Path<String>,
    Query(query): Query<ProfileQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let handle = handle.trim().trim_start_matches("u/").to_ascii_lowercase();
    if !(3..=32).contains(&handle.len())
        || !handle
            .bytes()
            .all(|value| value.is_ascii_lowercase() || value.is_ascii_digit() || value == b'_')
    {
        return Err(ApiError::Missing);
    }
    let tab = match query.tab.as_deref() {
        Some("activity") | Some("posts") | Some("replies") | Some("media") => query.tab.as_deref(),
        _ => Some("posts"),
    };
    Ok(Json(profile_payload(&db, &handle, tab).await?))
}

async fn my_profile(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let handle: String = sqlx::query_scalar("SELECT handle FROM authors WHERE id = ?1")
        .bind(author_id)
        .fetch_one(&db)
        .await?;
    let mut payload = profile_payload(&db, &handle, None).await?;
    if let Some(object) = payload.as_object_mut() {
        // Profile changes are deliberately outside the publication moderation
        // queue. Keep the field for API compatibility with older clients.
        object.insert("pending_change".into(), serde_json::Value::Null);
    }
    Ok(Json(payload))
}

async fn update_profile(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<ProfileUpdateRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let (display_name, bio, avatar_url, projects) = validate_profile_update(input)?;
    let current: (String, String, Option<String>) =
        sqlx::query_as("SELECT display_name, bio, avatar_url FROM authors WHERE id = ?1")
            .bind(author_id)
            .fetch_one(&db)
            .await?;
    if current == (display_name.clone(), bio.clone(), avatar_url.clone()) && projects.is_none() {
        return Err(ApiError::Invalid("There are no profile changes to submit"));
    }
    let mut tx = crate::db::begin_immediate(&db).await?;
    sqlx::query(
        "UPDATE authors
         SET display_name = ?2, bio = ?3, avatar_url = NULLIF(?4, ''), profile_updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id = ?1",
    )
    .bind(author_id)
    .bind(&display_name)
    .bind(&bio)
    .bind(&avatar_url)
    .execute(&mut *tx)
    .await?;
    if let Some(projects) = projects {
        sqlx::query("DELETE FROM author_projects WHERE author_id = ?1")
            .bind(author_id)
            .execute(&mut *tx)
            .await?;
        for (sort_order, project) in projects.iter().enumerate() {
            sqlx::query("INSERT INTO author_projects(author_id, name, url, favicon_url, github_url, sort_order) VALUES(?1,?2,?3,?4,?5,?6)")
                .bind(author_id).bind(&project.name).bind(&project.url).bind(&project.favicon_url)
                .bind(&project.github_url).bind(sort_order as i32).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    log_event(
        &db,
        "info",
        "profile.updated",
        serde_json::json!({
            "author_id": author_id,
            "moderation": "bypassed",
            "reason": "profile_changes_are_not_reviewed"
        }),
    )
    .await;
    Ok(Json(serde_json::json!({
        "status": "approved",
        "moderation_id": null,
        "severity": "none",
        "flags": [],
        "display_name": display_name,
        "bio": bio,
        "avatar_url": avatar_url.as_deref().filter(|value| !value.is_empty()).map_or(serde_json::Value::Null, |value| serde_json::Value::String(value.to_owned())),
        "message": "Profile updated immediately. Profile changes are not sent to moderation review."
    })))
}

async fn require_admin(headers: &HeaderMap, db: &SqlitePool) -> Result<i64, ApiError> {
    let author_id = authenticated_author(headers, db).await?;
    let is_admin: bool = sqlx::query_scalar("SELECT is_admin FROM authors WHERE id = ?1")
        .bind(author_id)
        .fetch_optional(db)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if !is_admin {
        return Err(ApiError::Forbidden);
    }
    Ok(author_id)
}
async fn admin_overview(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<AdminOverview>, ApiError> {
    require_admin(&headers, &db).await?;
    let row = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64)>(
        "SELECT
          (SELECT count(*) FROM authors WHERE password_hash IS NOT NULL),
          (SELECT count(*) FROM sessions WHERE julianday(expires_at) > julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now'))),
          (SELECT count(*) FROM communities),
          (SELECT count(*) FROM posts WHERE moderation_status = 'approved'),
          (SELECT count(*) FROM comments WHERE moderation_status = 'approved'),
          (SELECT count(*) FROM reports WHERE resolved_at IS NULL),
          (SELECT count(*) FROM media_assets),
          (SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()),
          (SELECT count(*) FROM system_logs),
          (SELECT count(*) FROM moderation_items WHERE kind <> 'profile' AND status IN ('pending', 'escalated'))",
    )
    .fetch_one(&db)
    .await?;
    Ok(Json(AdminOverview {
        runtime: operations::snapshot(&db),
        started_at: *STARTED_AT.get().expect("server start time"),
        users: row.0,
        active_sessions: row.1,
        communities: row.2,
        posts: row.3,
        comments: row.4,
        open_reports: row.5,
        media_assets: row.6,
        database_size_bytes: row.7,
        log_entries: row.8,
        pending_moderation: row.9,
    }))
}

async fn admin_uptime(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_admin(&headers, &db).await?;
    let pulse = tokio::fs::read_to_string(uptime_pulse_path())
        .await
        .ok()
        .and_then(|contents| serde_json::from_str::<serde_json::Value>(&contents).ok())
        .unwrap_or_else(|| serde_json::json!({"status":"unknown","recent":[]}));
    let pulse_url = pulse
        .get("url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let configured_url = std::env::var("SWARTZIT_CHECK_URL")
        .or_else(|_| std::env::var("SWARTZIT_ORIGIN"))
        .unwrap_or_else(|_| pulse_url.to_owned());
    let interval_seconds = std::env::var("SWARTZIT_CHECK_INTERVAL")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .or_else(|| {
            pulse
                .get("interval_seconds")
                .and_then(serde_json::Value::as_u64)
        });
    let timeout_seconds = std::env::var("SWARTZIT_CHECK_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    let configured = !configured_url.is_empty();
    Ok(Json(serde_json::json!({
        "pulse": pulse,
        "configuration": {
            "url": configured_url,
            "interval_seconds": interval_seconds,
            "timeout_seconds": timeout_seconds,
            "configured": configured
        }
    })))
}

async fn activity(State(db): State<SqlitePool>) -> Result<Json<serde_json::Value>, ApiError> {
    let orchard_enabled = instance_module_enabled(&db, "orchard").await?;
    let windows = if let Some(value) = operations::public_cache_get("activity.windows") {
        value
    } else {
        let value = operations::timed_query(
            "activity.windows",
            sqlx::query_scalar::<_, serde_json::Value>(
                "WITH windows(label, minutes) AS (VALUES ('last 5 minutes',5),('last 30 minutes',30),('last 4 hours',240)) SELECT json_group_array(json_object(
                    'label', label,
                    'minutes', minutes,
                    'users', (SELECT count(DISTINCT author_id) FROM (SELECT author_id FROM posts WHERE julianday(created_at) >= julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||minutes||' minutes')) UNION SELECT author_id FROM comments WHERE julianday(created_at) >= julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||minutes||' minutes'))) active),
                    'posts', (SELECT count(*) FROM posts WHERE julianday(created_at) >= julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||minutes||' minutes'))),
                    'comments', (SELECT count(*) FROM comments WHERE julianday(created_at) >= julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||minutes||' minutes')))
                 ) ORDER BY minutes)
                 FROM windows",
            )
            .fetch_one(&db),
        )
        .await?;
        operations::public_cache_put("activity.windows", value.clone());
        value
    };
    Ok(Json(serde_json::json!({
        "windows": windows,
        "features": {
            "orchard_enabled": orchard_enabled
        }
    })))
}
async fn subscriptions(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<Vec<String>>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let slugs = operations::timed_query(
        "subscriptions.batch",
        sqlx::query_scalar::<_, String>(
            "SELECT c.slug
             FROM community_subscriptions s
             JOIN communities c ON c.id = s.community_id
             WHERE s.author_id = ?1
             ORDER BY c.slug",
        )
        .bind(author_id)
        .fetch_all(&db),
    )
    .await?;
    Ok(Json(slugs))
}
fn normalize_x_author_handle(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let handle = trimmed.strip_prefix('@').unwrap_or(trimmed);
    if handle.is_empty()
        || handle.len() > 15
        || !handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(ApiError::Invalid(
            "Use an X handle with 1–15 letters, numbers, or underscores",
        ));
    }
    Ok(handle.to_ascii_lowercase())
}
async fn x_author_subscriptions(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<Vec<String>>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let handles = operations::timed_query(
        "x_author_subscriptions.list",
        sqlx::query_scalar::<_, String>(
            "SELECT handle FROM x_author_subscriptions WHERE author_id = ?1 ORDER BY handle",
        )
        .bind(author_id)
        .fetch_all(&db),
    )
    .await?;
    Ok(Json(handles))
}
async fn follow_x_author(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<XAuthorSubscriptionRequest>,
) -> Result<Json<XAuthorSubscriptionResponse>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let handle = normalize_x_author_handle(&input.handle)?;
    sqlx::query(
        "INSERT INTO x_author_subscriptions (author_id, handle) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
    )
    .bind(author_id)
    .bind(&handle)
    .execute(&db)
    .await?;
    Ok(Json(XAuthorSubscriptionResponse {
        handle: format!("@{handle}"),
        following: true,
    }))
}
async fn unfollow_x_author(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<XAuthorSubscriptionRequest>,
) -> Result<Json<XAuthorSubscriptionResponse>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let handle = normalize_x_author_handle(&input.handle)?;
    sqlx::query("DELETE FROM x_author_subscriptions WHERE author_id = ?1 AND handle = ?2")
        .bind(author_id)
        .bind(&handle)
        .execute(&db)
        .await?;
    Ok(Json(XAuthorSubscriptionResponse {
        handle: format!("@{handle}"),
        following: false,
    }))
}
fn normalize_buddy_handle(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    let raw = raw.strip_prefix("u/").unwrap_or(raw);
    let handle = raw.strip_prefix('@').unwrap_or(raw).to_ascii_lowercase();
    if !(3..=32).contains(&handle.len())
        || !handle
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(ApiError::Invalid("Use a valid Swartzit member handle"));
    }
    Ok(handle)
}

async fn buddy_list(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<Vec<Buddy>>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let buddies = sqlx::query_as::<_, Buddy>(
        "SELECT a.handle, NULLIF(a.display_name, '') AS display_name, a.avatar_url,
                f.pinned, f.created_at AS followed_at
         FROM buddy_follows f
         JOIN authors a ON a.id = f.followed_id
         WHERE f.follower_id = ?1
         ORDER BY f.pinned DESC, a.handle",
    )
    .bind(author_id)
    .fetch_all(&db)
    .await?;
    Ok(Json(buddies))
}

async fn follow_buddy(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_handle): Path<String>,
) -> Result<Json<BuddyResponse>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let handle = normalize_buddy_handle(&raw_handle)?;
    let target_id: i64 = sqlx::query_scalar("SELECT id FROM authors WHERE handle = ?1")
        .bind(&handle)
        .fetch_optional(&db)
        .await?
        .ok_or(ApiError::Missing)?;
    if target_id == author_id {
        return Err(ApiError::Invalid("You cannot follow yourself"));
    }
    sqlx::query(
        "INSERT INTO buddy_follows (follower_id, followed_id) VALUES (?1, ?2)
         ON CONFLICT (follower_id, followed_id) DO NOTHING",
    )
    .bind(author_id)
    .bind(target_id)
    .execute(&db)
    .await?;
    let pinned: bool = sqlx::query_scalar(
        "SELECT pinned FROM buddy_follows WHERE follower_id = ?1 AND followed_id = ?2",
    )
    .bind(author_id)
    .bind(target_id)
    .fetch_one(&db)
    .await?;
    Ok(Json(BuddyResponse {
        handle,
        following: true,
        pinned,
    }))
}

async fn unfollow_buddy(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_handle): Path<String>,
) -> Result<Json<BuddyResponse>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let handle = normalize_buddy_handle(&raw_handle)?;
    sqlx::query(
        "DELETE FROM buddy_follows WHERE follower_id = ?1 AND followed_id = (SELECT id FROM authors WHERE handle = ?2)",
    )
    .bind(author_id)
    .bind(&handle)
    .execute(&db)
    .await?;
    Ok(Json(BuddyResponse {
        handle,
        following: false,
        pinned: false,
    }))
}

async fn pin_buddy(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_handle): Path<String>,
    Json(input): Json<BuddyPinRequest>,
) -> Result<Json<BuddyResponse>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let handle = normalize_buddy_handle(&raw_handle)?;
    let updated = sqlx::query(
        "UPDATE buddy_follows SET pinned = ?3 WHERE follower_id = ?1 AND followed_id = (SELECT id FROM authors WHERE handle = ?2)",
    )
    .bind(author_id)
    .bind(&handle)
    .bind(input.pinned)
    .execute(&db)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::Invalid("Follow this member before pinning them"));
    }
    Ok(Json(BuddyResponse {
        handle,
        following: true,
        pinned: input.pinned,
    }))
}

async fn pin_profile_post(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(public_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let result = sqlx::query(
        "INSERT INTO author_pinned_posts (author_id, post_id)
         SELECT ?1, p.id
         FROM posts p
         WHERE p.public_id = ?2
           AND p.author_id = ?1
           AND p.moderation_status = 'approved'
         ON CONFLICT (author_id) DO UPDATE
         SET post_id = EXCLUDED.post_id, pinned_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(author_id)
    .bind(&public_id)
    .execute(&db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::Invalid(
            "Only your published posts can be pinned to your profile",
        ));
    }
    Ok(Json(serde_json::json!({
        "public_id": public_id,
        "pinned": true
    })))
}

async fn unpin_profile_post(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(public_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    sqlx::query(
        "DELETE FROM author_pinned_posts WHERE author_id = ?1 AND post_id = (SELECT id FROM posts WHERE public_id = ?2)",
    )
    .bind(author_id)
    .bind(&public_id)
    .execute(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "public_id": public_id,
        "pinned": false
    })))
}

async fn my_post_preferences(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let copy_link_after_post: Option<bool> = sqlx::query_scalar(
        "SELECT copy_link_after_post FROM author_post_preferences WHERE author_id = ?1",
    )
    .bind(author_id)
    .fetch_optional(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "copy_link_after_post": copy_link_after_post.unwrap_or(true)
    })))
}

async fn update_post_preferences(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<PostPreferencesRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    sqlx::query(
        "INSERT INTO author_post_preferences (author_id, copy_link_after_post)
         VALUES (?1, ?2)
         ON CONFLICT (author_id) DO UPDATE
         SET copy_link_after_post = EXCLUDED.copy_link_after_post,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(author_id)
    .bind(input.copy_link_after_post)
    .execute(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "copy_link_after_post": input.copy_link_after_post
    })))
}

async fn my_like_sharing(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let preferences: Option<(String, bool)> = sqlx::query_as(
        "SELECT visibility,
                CASE WHEN non_rated_only_configured THEN non_rated_only ELSE TRUE END
         FROM author_like_privacy WHERE author_id = ?1",
    )
    .bind(author_id)
    .fetch_optional(&db)
    .await?;
    let (visibility, non_rated_only) =
        preferences.unwrap_or_else(|| ("followers".to_owned(), true));
    let followers = sqlx::query_as::<_, LikeShareFollower>(
        "SELECT a.handle, NULLIF(a.display_name, '') AS display_name,
                (s.recipient_id IS NOT NULL) AS selected
         FROM buddy_follows f
         JOIN authors a ON a.id = f.follower_id
         LEFT JOIN author_like_share_recipients s
                ON s.author_id = ?1 AND s.recipient_id = a.id
         WHERE f.followed_id = ?1
         ORDER BY a.handle",
    )
    .bind(author_id)
    .fetch_all(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "visibility": visibility,
        "non_rated_only": non_rated_only,
        "followers": followers
    })))
}

async fn update_like_sharing(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<LikeSharingRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let visibility = input.visibility.trim();
    if !matches!(visibility, "followers" | "selected" | "hidden") {
        return Err(ApiError::Invalid(
            "Like sharing must be followers, selected, or hidden",
        ));
    }
    sqlx::query(
        "INSERT INTO author_like_privacy
             (author_id, visibility, non_rated_only, non_rated_only_configured)
         VALUES (?1, ?2, ?3, TRUE)
         ON CONFLICT (author_id) DO UPDATE
         SET visibility = EXCLUDED.visibility,
             non_rated_only = EXCLUDED.non_rated_only,
             non_rated_only_configured = TRUE,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(author_id)
    .bind(visibility)
    .bind(input.non_rated_only)
    .execute(&db)
    .await?;
    Ok(Json(serde_json::json!({
        "visibility": visibility,
        "non_rated_only": input.non_rated_only
    })))
}

async fn add_like_share_recipient(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_handle): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let handle = normalize_buddy_handle(&raw_handle)?;
    let recipient_id: i64 = sqlx::query_scalar("SELECT id FROM authors WHERE handle = ?1")
        .bind(&handle)
        .fetch_optional(&db)
        .await?
        .ok_or(ApiError::Missing)?;
    if recipient_id == author_id {
        return Err(ApiError::Invalid("You cannot select yourself"));
    }
    let follows: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM buddy_follows
             WHERE follower_id = ?2 AND followed_id = ?1
         )",
    )
    .bind(author_id)
    .bind(recipient_id)
    .fetch_one(&db)
    .await?;
    if !follows {
        return Err(ApiError::Invalid(
            "Only members who follow you can be selected",
        ));
    }
    sqlx::query(
        "INSERT INTO author_like_share_recipients (author_id, recipient_id)
         VALUES (?1, ?2) ON CONFLICT DO NOTHING",
    )
    .bind(author_id)
    .bind(recipient_id)
    .execute(&db)
    .await?;
    Ok(Json(
        serde_json::json!({"handle": handle, "selected": true}),
    ))
}

async fn remove_like_share_recipient(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_handle): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let handle = normalize_buddy_handle(&raw_handle)?;
    sqlx::query(
        "DELETE FROM author_like_share_recipients WHERE author_id = ?1 AND recipient_id = (SELECT id FROM authors WHERE handle = ?2)",
    )
    .bind(author_id)
    .bind(&handle)
    .execute(&db)
    .await?;
    Ok(Json(
        serde_json::json!({"handle": handle, "selected": false}),
    ))
}

async fn buddies_feed(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Query(query): Query<FeedQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let offset = query.validate()?;
    let ratings = query.ratings.as_deref();
    let mature_only = query.mature_only() && ratings.is_none();
    let hide_r = ratings.is_none() && !mature_only && query.hide_r();
    let hide_x = ratings.is_none() && !mature_only && query.hide_x();
    let post_select = POST_SELECT.replacen(
        " FROM posts p",
        ", buddy_likes.liked_by AS liked_by, buddy_likes.liked_at AS liked_at FROM posts p",
        1,
    );
    let sql = format!(
        "WITH buddy_likes AS (
             SELECT v.post_id,
                    json_group_array(DISTINCT buddy.handle ORDER BY buddy.handle) AS liked_by,
                    MAX(v.created_at) AS liked_at
             FROM post_votes v
             JOIN buddy_follows f ON f.followed_id = v.author_id
                                  AND f.follower_id = ?1 AND f.pinned
             JOIN authors buddy ON buddy.id = f.followed_id
             JOIN posts liked_post ON liked_post.id = v.post_id
                                  AND liked_post.moderation_status = 'approved'
             LEFT JOIN author_like_privacy privacy ON privacy.author_id = f.followed_id
             LEFT JOIN author_like_share_recipients selected
                    ON selected.author_id = f.followed_id AND selected.recipient_id = ?1
             WHERE v.value = 1
               AND COALESCE(privacy.visibility, 'followers') <> 'hidden'
               AND (COALESCE(privacy.visibility, 'followers') <> 'selected'
                    OR selected.recipient_id IS NOT NULL)
               AND (liked_post.content_rating = 'general'
                    OR (COALESCE(privacy.non_rated_only_configured, FALSE)
                        AND NOT COALESCE(privacy.non_rated_only, TRUE)))
             GROUP BY v.post_id
         )
         {post_select}
         JOIN buddy_likes ON buddy_likes.post_id = p.id
         WHERE p.moderation_status = 'approved'
           AND (CASE WHEN ?2 = '' THEN 1 WHEN substr(?2,1,1)='!' THEN p.id NOT IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH substr(?2,2)) ELSE p.id IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH ?2) END)
           AND (?3 IS NULL OR c.slug = ?3)
           AND (NOT ?5 OR p.content_rating <> 'r')
           AND (NOT ?6 OR p.content_rating <> 'x')
           AND (NOT ?7 OR p.content_rating IN ('r', 'x'))
           AND (?8 IS NULL OR (?8 = 'r' AND p.content_rating = 'r')
             OR (?8 = 'x' AND p.content_rating = 'x')
             OR (?8 = 'rx' AND p.content_rating IN ('r', 'x')))
         ORDER BY buddy_likes.liked_at DESC, p.id DESC
         LIMIT {} OFFSET ?4",
        FEED_PAGE_SIZE + 1
    );
    let mut posts: Vec<Post> = operations::timed_query(
        "feed.buddies",
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(author_id)
            .bind(fts_query(query.q.as_deref().unwrap_or("").trim()))
            .bind(&query.community)
            .bind(offset)
            .bind(hide_r)
            .bind(hide_x)
            .bind(mature_only)
            .bind(ratings)
            .fetch_all(&db),
    )
    .await?;
    let has_more = posts.len() > FEED_PAGE_SIZE as usize;
    posts.truncate(FEED_PAGE_SIZE as usize);
    let mut value = serde_json::json!({"posts": posts, "has_more": has_more});
    attach_your_votes(&db, &headers, &mut value).await;
    Ok(Json(value))
}
async fn logout(State(db): State<SqlitePool>, headers: HeaderMap) -> Result<StatusCode, ApiError> {
    let value = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(token) = value.strip_prefix("Bearer ") else {
        return Err(ApiError::Unauthorized);
    };
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::Unauthorized);
    }
    let token_hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?1")
        .bind(token_hash)
        .execute(&db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn create_community(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<CreateCommunityRequest>,
) -> Result<(StatusCode, Json<Community>), ApiError> {
    let _author_id = authenticated_author(&headers, &db).await?;
    let slug = input.slug.trim().to_ascii_lowercase();
    let name = input.name.trim();
    let description = input.description.as_deref().unwrap_or("").trim();
    if !(1..=40).contains(&slug.len())
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ApiError::Invalid(
            "Slug must be 1-40 lowercase letters, numbers, or underscores",
        ));
    }
    if name.is_empty() || name.len() > 100 || description.len() > 1000 {
        return Err(ApiError::Invalid(
            "Community name or description is outside the allowed length",
        ));
    }
    let community = sqlx::query_as::<_, Community>("INSERT INTO communities (slug, name, description) VALUES (?1, ?2, ?3) RETURNING slug, name, description, 0 AS post_count, app_visible").bind(&slug).bind(name).bind(description).fetch_optional(&db).await.map_err(|e| if matches!(e, sqlx::Error::Database(ref db) if db.is_unique_violation()) { ApiError::Invalid("That community slug is already in use") } else { ApiError::Database(e) })?;
    operations::clear_public_cache();
    Ok((
        StatusCode::CREATED,
        Json(community.ok_or(ApiError::Invalid("Could not create community"))?),
    ))
}
async fn subscribe(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Json<SubscriptionResponse>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let community = slug.trim().to_ascii_lowercase();
    let inserted = sqlx::query("INSERT INTO community_subscriptions (community_id, author_id) SELECT id, ?1 FROM communities WHERE slug = ?2 ON CONFLICT DO NOTHING").bind(author_id).bind(&community).execute(&db).await?;
    if inserted.rows_affected() == 0 {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM communities WHERE slug = ?1)")
                .bind(&community)
                .fetch_one(&db)
                .await?;
        if !exists {
            return Err(ApiError::Missing);
        }
    }
    Ok(Json(SubscriptionResponse {
        community,
        subscribed: true,
    }))
}
async fn unsubscribe(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Json<SubscriptionResponse>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let community = slug.trim().to_ascii_lowercase();
    sqlx::query("DELETE FROM community_subscriptions WHERE author_id = ?1 AND community_id = (SELECT id FROM communities WHERE slug = ?2)").bind(author_id).bind(&community).execute(&db).await?;
    Ok(Json(SubscriptionResponse {
        community,
        subscribed: false,
    }))
}
async fn subscription_status(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Json<SubscriptionResponse>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let community = slug.trim().to_ascii_lowercase();
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM communities WHERE slug = ?1)")
            .bind(&community)
            .fetch_one(&db)
            .await?;
    if !exists {
        return Err(ApiError::Missing);
    }
    let subscribed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM community_subscriptions s JOIN communities c ON c.id = s.community_id WHERE s.author_id = ?1 AND c.slug = ?2)").bind(author_id).bind(&community).fetch_one(&db).await?;
    Ok(Json(SubscriptionResponse {
        community,
        subscribed,
    }))
}
async fn report(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<ReportRequest>,
) -> Result<(StatusCode, Json<ReportResponse>), ApiError> {
    let reporter_id = authenticated_author(&headers, &db).await?;
    let reason = input.reason.trim();
    if reason.is_empty()
        || reason.len() > 1000
        || input.post_id.is_some() == input.comment_id.is_some()
    {
        return Err(ApiError::Invalid(
            "Provide a reason and exactly one post_id or comment_id",
        ));
    }
    let valid: bool = if let Some(post_id) = input.post_id {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM posts WHERE id = ?1 AND moderation_status = 'approved')",
        )
        .bind(post_id)
        .fetch_one(&db)
        .await?
    } else {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM comments WHERE id = ?1 AND moderation_status = 'approved')")
            .bind(input.comment_id)
            .fetch_one(&db)
            .await?
    };
    if !valid {
        return Err(ApiError::Missing);
    }
    let row = sqlx::query_as::<_, ReportResponse>("INSERT INTO reports (reporter_id, post_id, comment_id, reason) VALUES (?1, ?2, ?3, ?4) RETURNING id, reason").bind(reporter_id).bind(input.post_id).bind(input.comment_id).bind(reason).fetch_one(&db).await?;
    Ok((StatusCode::CREATED, Json(row)))
}
async fn register_media(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<RegisterMediaRequest>,
) -> Result<(StatusCode, Json<MediaAsset>), ApiError> {
    let _author_id = authenticated_author(&headers, &db).await?;
    let hash = input.content_hash.trim().to_ascii_lowercase();
    let media_type = input.media_type.trim().to_ascii_lowercase();
    if hash.len() < 32 || hash.len() > 128 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::Invalid(
            "Content hash must be a hexadecimal digest",
        ));
    }
    if !["image", "video", "audio", "file"].contains(&media_type.as_str()) || input.byte_size < 0 {
        return Err(ApiError::Invalid("Media type or size is invalid"));
    }
    // X display standard: in-feed images are 1200x675 at most 5 MB.
    if media_type == "image" && input.byte_size > 5_242_880 {
        return Err(ApiError::Invalid("Images must be at most 5 MB"));
    }
    if input
        .magnet_uri
        .as_ref()
        .is_some_and(|uri| !uri.starts_with("magnet:?"))
    {
        return Err(ApiError::Invalid("Magnet URI must start with magnet:?"));
    }
    let row = sqlx::query_as::<_, MediaAsset>("INSERT INTO media_assets (content_hash, media_type, byte_size, magnet_uri) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (content_hash) DO UPDATE SET magnet_uri = COALESCE(EXCLUDED.magnet_uri, media_assets.magnet_uri) RETURNING id, content_hash, media_type, byte_size, magnet_uri").bind(hash).bind(media_type).bind(input.byte_size).bind(input.magnet_uri).fetch_one(&db).await?;
    Ok((StatusCode::CREATED, Json(row)))
}
async fn attach_media(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(post_id): Path<i64>,
    Json(input): Json<AttachMediaRequest>,
) -> Result<StatusCode, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let position = input.position.unwrap_or(0);
    if position < 0 {
        return Err(ApiError::Invalid("Media position must be non-negative"));
    }
    let result = sqlx::query("INSERT INTO post_media (post_id, media_id, position) SELECT p.id, m.id, ?3 FROM posts p CROSS JOIN media_assets m WHERE p.id = ?1 AND p.author_id = ?2 AND m.id = ?4 ON CONFLICT (post_id, media_id) DO UPDATE SET position = EXCLUDED.position").bind(post_id).bind(author_id).bind(position).bind(input.media_id).execute(&db).await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::Invalid("Post or media asset was not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn media(
    State(db): State<SqlitePool>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let row: Option<MediaOverviewRow> = sqlx::query_as(
        "SELECT id, content_hash, media_type, byte_size, magnet_uri,
                COALESCE(NULLIF(mime_type, ''), content_type), storage_backend, variants
         FROM media_assets WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(&db)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::Missing);
    };
    Ok(Json(serde_json::json!({
        "id": row.id,
        "content_hash": row.content_hash,
        "media_type": row.media_type,
        "byte_size": row.byte_size,
        "magnet_uri": row.magnet_uri,
        "mime_type": row.mime_type,
        "storage_backend": row.storage_backend,
        "src": format!("/media/{}", row.id),
        "original_src": format!("/media/{}/original", row.id),
        "thumbnail_src": row.variants.get("thumbnail").map(|_| format!("/media/{}/thumbnail", row.id)),
    })))
}
async fn create_post(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<CreatePostRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let title = input.title.trim();
    let body = input.body.trim();
    let community = normalize_community_slug(&input.community);
    let content_rating = validate_content_rating(input.content_rating.as_deref())?;
    if title.is_empty() || title.len() > 300 || body.len() > 50000 {
        return Err(ApiError::Invalid(
            "Title or body is outside the allowed length",
        ));
    }
    let moderation_enabled = instance_module_enabled(&db, "moderation").await?;
    let (severity, flags, urgent) = if moderation_enabled {
        let analysis = analyze_user_content(&db, author_id, &format!("{title}\n{body}")).await?;
        (
            analysis.severity.clone(),
            flags_json(&analysis),
            analysis.urgent,
        )
    } else {
        ("none".to_owned(), serde_json::json!([]), false)
    };
    let publication_status = if moderation_enabled {
        "pending"
    } else {
        "approved"
    };
    let mut tx = crate::db::begin_immediate(&db).await?;
    let result = sqlx::query_as::<_, CreatedPost>(
        "INSERT INTO posts (
           community_id, author_id, title, body, content_rating, content_rating_source, moderation_status
         )
         SELECT id, ?1, ?2, ?3, ?5, ?6, ?7
         FROM communities
         WHERE slug = ?4
         RETURNING id, public_id, title, ?4 AS community",
    )
    .bind(author_id)
    .bind(title)
    .bind(body)
    .bind(&community)
    .bind(&content_rating)
    .bind("uploader")
    .bind(publication_status)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::Missing)?;
    let moderation_id = if moderation_enabled {
        let moderation_id: i64 = sqlx::query_scalar(
            "INSERT INTO moderation_items(
               kind, target_id, author_id, status, severity, flags, rule_version, urgent
             ) VALUES ('post', ?1, ?2, 'pending', ?3, ?4, ?5, ?6)
             RETURNING id",
        )
        .bind(result.id)
        .bind(author_id)
        .bind(&severity)
        .bind(flags.clone())
        .bind(moderation::RULE_VERSION)
        .bind(urgent)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE posts SET moderation_item_id = ?2 WHERE id = ?1")
            .bind(result.id)
            .bind(moderation_id)
            .execute(&mut *tx)
            .await?;
        Some(moderation_id)
    } else {
        None
    };
    tx.commit().await?;
    operations::clear_public_cache();
    log_event(
        &db,
        "info",
        if moderation_enabled {
            "moderation.submitted"
        } else {
            "post.published"
        },
        serde_json::json!({
            "kind": "post",
            "moderation_id": moderation_id,
            "author_id": author_id,
            "severity": severity,
            "urgent": urgent,
            "moderation": if moderation_enabled { "enabled" } else { "disabled" }
        }),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": result.id,
            "public_id": result.public_id,
            "title": result.title,
            "community": result.community,
            "status": publication_status,
            "severity": severity,
            "flags": flags,
            "moderation_id": moderation_id,
            "message": if moderation_enabled { "Your discussion is waiting for moderator review." } else { "Your discussion is published." }
        })),
    ))
}
async fn create_comment(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(post_id): Path<i64>,
    Json(input): Json<CreateCommentRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let author_id = active_author(&headers, &db).await?;
    let body = input.body.trim();
    let source = input
        .source
        .map(imports::validate_comment_source)
        .transpose()?;
    if (body.is_empty() && source.is_none()) || body.len() > 10000 {
        return Err(ApiError::Invalid(
            "Comment must include text or an external post and be 10000 characters or fewer",
        ));
    }
    let mut moderation_text = body.to_owned();
    if let Some(source) = &source {
        if let Some(source_body) = source.get("body").and_then(serde_json::Value::as_str) {
            if !moderation_text.is_empty() && !source_body.is_empty() {
                moderation_text.push_str("\n\n");
            }
            moderation_text.push_str(source_body);
        }
        if moderation_text.trim().is_empty()
            && let Some(source_url) = source.get("source_url").and_then(serde_json::Value::as_str)
        {
            moderation_text.push_str(source_url);
        }
    }
    let moderation_enabled = instance_module_enabled(&db, "moderation").await?;
    let (severity, flags, urgent) = if moderation_enabled {
        let analysis = analyze_user_content(&db, author_id, &moderation_text).await?;
        (
            analysis.severity.clone(),
            flags_json(&analysis),
            analysis.urgent,
        )
    } else {
        ("none".to_owned(), serde_json::json!([]), false)
    };
    let publication_status = if moderation_enabled {
        "pending"
    } else {
        "approved"
    };
    let mut tx = crate::db::begin_immediate(&db).await?;
    let result = sqlx::query_as::<_, CreatedComment>(
        "INSERT INTO comments (
           post_id, author_id, parent_id, body, source, moderation_status
         )
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE EXISTS (
           SELECT 1 FROM posts WHERE id = ?1 AND moderation_status = 'approved'
         )
         AND (
           ?3 IS NULL OR EXISTS (
             SELECT 1 FROM comments
             WHERE id = ?3 AND post_id = ?1 AND moderation_status = 'approved'
           )
         )
         RETURNING id, post_id, parent_id, body, source, (SELECT handle FROM authors WHERE id = ?2) AS author",
    )
    .bind(post_id)
    .bind(author_id)
    .bind(input.parent_id)
    .bind(body)
    .bind(&source)
    .bind(publication_status)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::Invalid(
        "Post or parent comment is not available for replies",
    ))?;
    let moderation_id = if moderation_enabled {
        let moderation_id: i64 = sqlx::query_scalar(
            "INSERT INTO moderation_items(
               kind, target_id, author_id, status, severity, flags, rule_version, urgent
             ) VALUES ('comment', ?1, ?2, 'pending', ?3, ?4, ?5, ?6)
             RETURNING id",
        )
        .bind(result.id)
        .bind(author_id)
        .bind(&severity)
        .bind(flags.clone())
        .bind(moderation::RULE_VERSION)
        .bind(urgent)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE comments SET moderation_item_id = ?2 WHERE id = ?1")
            .bind(result.id)
            .bind(moderation_id)
            .execute(&mut *tx)
            .await?;
        Some(moderation_id)
    } else {
        None
    };
    tx.commit().await?;
    operations::clear_public_cache();
    log_event(
        &db,
        "info",
        if moderation_enabled {
            "moderation.submitted"
        } else {
            "comment.published"
        },
        serde_json::json!({
            "kind": "comment",
            "moderation_id": moderation_id,
            "author_id": author_id,
            "severity": severity,
            "urgent": urgent,
            "moderation": if moderation_enabled { "enabled" } else { "disabled" }
        }),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": result.id,
            "post_id": result.post_id,
            "parent_id": result.parent_id,
            "body": result.body,
            "source": result.source,
            "author": result.author,
            "status": publication_status,
            "severity": severity,
            "flags": flags,
            "moderation_id": moderation_id,
            "message": if moderation_enabled { "Your comment is waiting for moderator review." } else { "Your comment is published." }
        })),
    ))
}
async fn vote(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(post_id): Path<i64>,
    Json(input): Json<VoteRequest>,
) -> Result<Json<VoteResponse>, ApiError> {
    let author_id = active_author(&headers, &db).await?;
    if ![-1, 0, 1].contains(&input.value) {
        return Err(ApiError::Invalid("Vote must be -1, 0, or 1"));
    }
    let approved: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE id = ?1 AND moderation_status = 'approved')",
    )
    .bind(post_id)
    .fetch_one(&db)
    .await?;
    if !approved {
        return Err(ApiError::Missing);
    }
    let mut tx = crate::db::begin_immediate(&db).await?;
    if input.value == 0 {
        sqlx::query("DELETE FROM post_votes WHERE post_id = ?1 AND author_id = ?2")
            .bind(post_id)
            .bind(author_id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("INSERT INTO post_votes (post_id, author_id, value) VALUES (?1, ?2, ?3) ON CONFLICT (post_id, author_id) DO UPDATE SET value = EXCLUDED.value").bind(post_id).bind(author_id).bind(input.value).execute(&mut *tx).await?;
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM posts WHERE id = ?1)")
        .bind(post_id)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(ApiError::Missing);
    }
    let score: i64 =
        sqlx::query_scalar("SELECT COALESCE(sum(value), 0) FROM post_votes WHERE post_id = ?1")
            .bind(post_id)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    operations::clear_public_cache();
    Ok(Json(VoteResponse {
        post_id,
        score,
        your_vote: (input.value != 0).then_some(input.value),
    }))
}
async fn communities(
    State(db): State<SqlitePool>,
    Query(client): Query<ClientQuery>,
) -> Result<Json<Vec<Community>>, ApiError> {
    let app = client.app()?;
    let only_app = |rows: Vec<Community>| -> Vec<Community> {
        if app {
            rows.into_iter().filter(|c| c.app_visible).collect()
        } else {
            rows
        }
    };
    if let Some(value) = operations::public_cache_get("communities")
        && let Ok(rows) = serde_json::from_value::<Vec<Community>>(value)
    {
        return Ok(Json(only_app(rows)));
    }
    let rows: Vec<Community> = operations::timed_query(
        "communities.list",
        sqlx::query_as("SELECT c.slug, c.name, c.description, (SELECT count(*) FROM posts p WHERE p.community_id = c.id AND p.moderation_status = 'approved') AS post_count, c.app_visible FROM communities c ORDER BY c.name").fetch_all(&db),
    )
    .await?;
    if let Ok(value) = serde_json::to_value(&rows) {
        operations::public_cache_put("communities", value);
    }
    Ok(Json(only_app(rows)))
}
async fn community(
    State(db): State<SqlitePool>,
    Path(slug): Path<String>,
) -> Result<Json<Community>, ApiError> {
    Ok(Json(sqlx::query_as("SELECT c.slug, c.name, c.description, (SELECT count(*) FROM posts p WHERE p.community_id = c.id AND p.moderation_status = 'approved') AS post_count, c.app_visible FROM communities c WHERE c.slug = ?1").bind(slug).fetch_optional(&db).await?.ok_or(ApiError::Missing)?))
}
/// Stamp the viewer's own vote onto a post payload.
///
/// This runs after any cache lookup so the shared public cache never stores
/// per-viewer state. `payload` is either `{"posts": [...]}`, a bare post array,
/// or a single post object. Anonymous and suspended viewers are left untouched
/// rather than treated as an error, because a feed must still render.
async fn attach_your_votes(db: &SqlitePool, headers: &HeaderMap, payload: &mut serde_json::Value) {
    let Ok(author_id) = active_author(headers, db).await else {
        return;
    };
    let mut seen: Vec<i64> = Vec::new();
    let mut collect = |post: &serde_json::Value| {
        if let Some(id) = post.get("id").and_then(serde_json::Value::as_i64)
            && !seen.contains(&id)
        {
            seen.push(id);
        }
    };
    match payload {
        serde_json::Value::Array(posts) => posts.iter().for_each(collect),
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(posts)) = map.get("posts") {
                posts.iter().for_each(collect);
            } else if let Some(post) = map.get("post") {
                collect(post);
            }
        }
        _ => return,
    }
    if seen.is_empty() {
        return;
    }
    let Ok(rows) = sqlx::query_as::<_, (i64, i16)>(
        // Bind the ID list as JSON and expand it within SQLite.
        "SELECT post_id, value FROM post_votes WHERE author_id = ?1 AND post_id IN (SELECT value FROM json_each(?2))",
    )
    .bind(author_id)
    .bind(serde_json::json!(seen))
    .fetch_all(db)
    .await
    else {
        return;
    };
    let mut votes: std::collections::HashMap<i64, i16> = rows.into_iter().collect();
    // Only posts the viewer has actually voted on need a key. A missing
    // `your_vote` reads as "no vote" on the client, which is the correct
    // default and keeps the response smaller than the full post list.
    let mut stamp = |post: &mut serde_json::Value| {
        let Some(id) = post.get("id").and_then(serde_json::Value::as_i64) else {
            return;
        };
        let Some(vote) = votes.remove(&id) else {
            return;
        };
        if let Some(target) = post.as_object_mut() {
            target.insert("your_vote".to_string(), vote.into());
        }
    };
    match payload {
        serde_json::Value::Array(posts) => posts.iter_mut().for_each(stamp),
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(posts)) = map.get_mut("posts") {
                posts.iter_mut().for_each(stamp);
            } else if let Some(post) = map.get_mut("post") {
                stamp(post);
            }
        }
        _ => {}
    }
}

async fn posts(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Query(query): Query<FeedQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let offset = query.validate()?;
    let q = query.q.as_deref().unwrap_or("").trim();
    let order = imports::order(query.sort.as_deref())?;
    let app = app_client(query.client.as_deref())?;
    if app && (query.ratings.is_some() || query.mature_only()) {
        return Err(ApiError::Invalid("Apps receive general-rated posts only"));
    }
    let ratings = query.ratings.as_deref();
    let mature_only = query.mature_only() && ratings.is_none();
    // Positive rated-feed selections must not inherit the default X-hidden
    // preference or an exclusion from the mixed timeline. App clients never
    // receive R- or X-rated posts.
    let hide_r = app || (ratings.is_none() && !mature_only && query.hide_r());
    let hide_x = app || (ratings.is_none() && !mature_only && query.hide_x());
    let bible_scope = match query.scope.as_deref() {
        None | Some("") | Some("all") => false,
        Some("bible") => true,
        Some(_) => return Err(ApiError::Invalid("Feed scope must be all or bible")),
    };
    let media_filter = match query.media.as_deref() {
        None | Some("") | Some("all") => None,
        Some(kind @ ("video" | "audio")) => Some(kind),
        Some(_) => return Err(ApiError::Invalid("Media must be video or audio")),
    };
    let bible_slugs = serde_json::json!(
        admin::BIBLE_COMMUNITIES
            .iter()
            .map(|(slug, _, _)| *slug)
            .collect::<Vec<_>>()
    )
    .to_string();
    let sql = format!(
        "{POST_SELECT} WHERE p.moderation_status = 'approved' AND (?1 IS NULL OR c.slug = ?1) AND (NOT ?8 OR c.slug IN (SELECT value FROM json_each(?9))) AND (NOT ?10 OR c.app_visible = 1) AND (?11 IS NULL OR EXISTS (SELECT 1 FROM external_posts e WHERE e.post_id = p.id AND ((?11 = 'video' AND e.provider = 'youtube') OR EXISTS (SELECT 1 FROM json_each(e.media) m WHERE m.type = 'object' AND json_extract(m.value, '$.kind') = ?11)))) AND (CASE WHEN ?2 = '' THEN 1 WHEN substr(?2,1,1)='!' THEN p.id NOT IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH substr(?2,2)) ELSE p.id IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH ?2) END) AND (NOT ?4 OR p.content_rating <> 'r') AND (NOT ?5 OR p.content_rating <> 'x') AND (NOT ?6 OR p.content_rating IN ('r', 'x')) AND (?7 IS NULL OR (?7 = 'r' AND p.content_rating = 'r') OR (?7 = 'x' AND p.content_rating = 'x') OR (?7 = 'rx' AND p.content_rating IN ('r', 'x'))) ORDER BY {order}, p.id DESC LIMIT {} OFFSET ?3",
        FEED_PAGE_SIZE + 1
    );
    // The cache is shared by every reader, so the key includes the exact rated
    // selection as well as the mixed-feed exclusions.
    let cache_key = if offset == 0 && q.is_empty() && query.community.is_none() {
        Some(format!(
            "posts:{}:{}:{}:{}:{}:{}:{}:{}",
            query.sort.as_deref().unwrap_or("newest"),
            hide_r,
            hide_x,
            mature_only,
            ratings.unwrap_or("all"),
            if bible_scope { "bible" } else { "all" },
            if app { "app" } else { "web" },
            media_filter.unwrap_or("any"),
        ))
    } else {
        None
    };
    if let Some(key) = &cache_key
        && let Some(mut value) = operations::public_cache_get(key)
    {
        // The cache holds viewer-neutral posts only; the viewer's own vote is
        // stamped on after the lookup so it is never shared between readers.
        attach_your_votes(&db, &headers, &mut value).await;
        return Ok(Json(value));
    }
    let mut posts: Vec<Post> = operations::timed_query(
        "feed.public",
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&query.community)
            .bind(fts_query(q))
            .bind(offset)
            .bind(hide_r)
            .bind(hide_x)
            .bind(mature_only)
            .bind(ratings)
            .bind(bible_scope)
            .bind(&bible_slugs)
            .bind(app)
            .bind(media_filter)
            .fetch_all(&db),
    )
    .await?;
    let has_more = posts.len() > FEED_PAGE_SIZE as usize;
    posts.truncate(FEED_PAGE_SIZE as usize);
    let mut value = serde_json::json!({"posts": posts, "has_more": has_more});
    if let Some(key) = cache_key {
        operations::public_cache_put(key, value.clone());
    }
    attach_your_votes(&db, &headers, &mut value).await;
    Ok(Json(value))
}
async fn home_feed(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Query(query): Query<FeedQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let author_id = authenticated_author(&headers, &db).await?;
    let order = imports::order(query.sort.as_deref())?;
    let offset = query.validate()?;
    let ratings = query.ratings.as_deref();
    let mature_only = query.mature_only() && ratings.is_none();
    let hide_r = ratings.is_none() && !mature_only && query.hide_r();
    let hide_x = ratings.is_none() && !mature_only && query.hide_x();
    let sql = format!(
        "{POST_SELECT} WHERE p.moderation_status = 'approved' AND (EXISTS (SELECT 1 FROM community_subscriptions s WHERE s.community_id = p.community_id AND s.author_id = ?1) OR EXISTS (SELECT 1 FROM external_posts e JOIN x_author_subscriptions xs ON xs.author_id = ?1 AND xs.handle = lower(ltrim(trim(e.source_author), '@')) WHERE e.post_id = p.id AND e.provider = 'x')) AND (CASE WHEN ?2 = '' THEN 1 WHEN substr(?2,1,1)='!' THEN p.id NOT IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH substr(?2,2)) ELSE p.id IN (SELECT rowid FROM posts_fts WHERE posts_fts MATCH ?2) END) AND (?3 IS NULL OR c.slug = ?3) AND (NOT ?5 OR p.content_rating <> 'r') AND (NOT ?6 OR p.content_rating <> 'x') AND (NOT ?7 OR p.content_rating IN ('r', 'x')) AND (?8 IS NULL OR (?8 = 'r' AND p.content_rating = 'r') OR (?8 = 'x' AND p.content_rating = 'x') OR (?8 = 'rx' AND p.content_rating IN ('r', 'x'))) ORDER BY {order}, p.id DESC LIMIT {} OFFSET ?4",
        FEED_PAGE_SIZE + 1
    );
    let mut posts: Vec<Post> = operations::timed_query(
        "feed.following",
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(author_id)
            .bind(fts_query(query.q.as_deref().unwrap_or("").trim()))
            .bind(&query.community)
            .bind(offset)
            .bind(hide_r)
            .bind(hide_x)
            .bind(mature_only)
            .bind(ratings)
            .fetch_all(&db),
    )
    .await?;
    let has_more = posts.len() > FEED_PAGE_SIZE as usize;
    posts.truncate(FEED_PAGE_SIZE as usize);
    let mut value = serde_json::json!({"posts": posts, "has_more": has_more});
    attach_your_votes(&db, &headers, &mut value).await;
    Ok(Json(value))
}
async fn post(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(client): Query<ClientQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let app = client.app()?;
    let post: Post = if let Ok(id) = raw_id.parse::<i64>() {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{POST_SELECT} WHERE p.moderation_status = 'approved' AND p.id = ?1"
        )))
        .bind(id)
        .fetch_optional(&db)
        .await?
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{POST_SELECT} WHERE p.moderation_status = 'approved' AND p.public_id = ?1"
        )))
        .bind(&raw_id)
        .fetch_optional(&db)
        .await?
    }
    .ok_or(ApiError::Missing)?;
    let id = post.id;
    if app {
        // An app client may only open what its feeds could show it.
        let visible: bool = sqlx::query_scalar(
            "SELECT c.app_visible FROM posts p JOIN communities c ON c.id = p.community_id WHERE p.id = ?1",
        )
        .bind(id)
        .fetch_one(&db)
        .await?;
        if !visible || post.content_rating != "general" {
            return Err(ApiError::Missing);
        }
    }
    // Bounded for the initial reader; expose truncation instead of silently losing replies.
    let mut comments: Vec<Comment> = sqlx::query_as("SELECT cm.id, cm.parent_id, cm.body, cm.source, a.handle AS author, cm.created_at FROM comments cm JOIN authors a ON a.id = cm.author_id WHERE cm.post_id = ?1 AND cm.moderation_status = 'approved' ORDER BY cm.id LIMIT 501").bind(id).fetch_all(&db).await?;
    let comments_truncated = comments.len() > 500;
    comments.truncate(500);
    let media: Vec<MediaAsset> = sqlx::query_as("SELECT m.id, m.content_hash, m.media_type, m.byte_size, m.magnet_uri FROM post_media pm JOIN media_assets m ON m.id = pm.media_id WHERE pm.post_id = ?1 ORDER BY pm.position, m.id").bind(id).fetch_all(&db).await?;
    let draw_feedback = if is_draw_things_source(&post.source) {
        Some(draw_things_feedback_summary(&db, id).await?)
    } else {
        None
    };
    let mut article_series = Vec::new();
    if let Some((package_id, pack_id)) = post.source.as_ref().and_then(|source| {
        let config = source.get("generation_config")?;
        let package_id = config.get("package_id")?.as_str()?;
        let pack_id = config.get("pack")?.get("id")?.as_str()?;
        (config.get("content_kind")?.as_str()? == "article").then_some((package_id, pack_id))
    }) {
        article_series = sqlx::query_as::<_, ArticleSeriesItem>(
            "SELECT p.public_id,p.title,CASE WHEN CAST(e.generation_config->>'unit_order' AS TEXT) <> '' AND CAST(e.generation_config->>'unit_order' AS TEXT) NOT GLOB '*[^0-9]*' THEN CAST(e.generation_config->>'unit_order' AS INTEGER) ELSE 0 END AS unit_order FROM posts p JOIN external_posts e ON e.post_id=p.id WHERE p.moderation_status='approved' AND e.provider='runner' AND e.generation_config->>'content_kind'='article' AND e.generation_config->>'package_id'=?1 AND e.generation_config->'pack'->>'id'=?2 ORDER BY unit_order,p.id LIMIT 64"
        )
        .bind(package_id)
        .bind(pack_id)
        .fetch_all(&db)
        .await?;
    }
    let mut value = serde_json::json!({"post": post, "comments": comments, "comments_truncated": comments_truncated, "media": media, "draw_feedback": draw_feedback, "article_series": article_series});
    attach_your_votes(&db, &headers, &mut value).await;
    Ok(Json(value))
}
async fn export(
    State(db): State<SqlitePool>,
    Query(query): Query<FeedQuery>,
) -> Result<Json<ExportBundle>, ApiError> {
    query.validate()?;
    let communities: Vec<CommunityExport> = sqlx::query_as("SELECT slug, name, description FROM communities WHERE (?1 IS NULL OR slug = ?1) ORDER BY slug")
        .bind(&query.community).fetch_all(&db).await?;
    let posts: Vec<PostExport> = sqlx::query_as("SELECT p.id, c.slug AS community, a.handle AS author, p.title, p.body, p.content_rating, p.created_at FROM posts p JOIN communities c ON c.id = p.community_id JOIN authors a ON a.id = p.author_id WHERE p.moderation_status = 'approved' AND (?1 IS NULL OR c.slug = ?1) ORDER BY p.id LIMIT 10000")
        .bind(&query.community).fetch_all(&db).await?;
    let comments: Vec<CommentExport> = sqlx::query_as("SELECT cm.id, cm.post_id, cm.parent_id, a.handle AS author, cm.body, cm.source, cm.created_at FROM comments cm JOIN authors a ON a.id = cm.author_id JOIN posts p ON p.id = cm.post_id JOIN communities c ON c.id = p.community_id WHERE cm.moderation_status = 'approved' AND p.moderation_status = 'approved' AND (?1 IS NULL OR c.slug = ?1) ORDER BY cm.id LIMIT 50000")
        .bind(&query.community).fetch_all(&db).await?;
    let media: Vec<ExportMedia> = sqlx::query_as("SELECT pm.post_id, pm.media_id, pm.position, m.content_hash, m.media_type, m.byte_size, m.magnet_uri FROM post_media pm JOIN media_assets m ON m.id = pm.media_id JOIN posts p ON p.id = pm.post_id JOIN communities c ON c.id = p.community_id WHERE p.moderation_status = 'approved' AND (?1 IS NULL OR c.slug = ?1) ORDER BY pm.post_id, pm.position LIMIT 50000")
        .bind(&query.community).fetch_all(&db).await?;
    Ok(Json(ExportBundle {
        format: "swartzit-public-v1",
        exported_at: Utc::now(),
        communities,
        posts,
        comments,
        media,
    }))
}
// SQL audit (sqlx 0.9 AssertSqlSafe): the dynamic parts of these queries are only compile-time constants
// (POST_SELECT, FEED_PAGE_SIZE) and `imports::order()`, which maps the client's sort key to a fixed &'static str
// from a whitelist. No request-supplied text is ever interpolated; values are always bound parameters.
async fn feed(State(db): State<SqlitePool>) -> Result<axum::response::Response, ApiError> {
    let posts: Vec<Post> = sqlx::query_as(sqlx::AssertSqlSafe(format!("{POST_SELECT} WHERE p.moderation_status = 'approved' ORDER BY p.created_at DESC, p.id DESC LIMIT 50")))
    .fetch_all(&db)
    .await?;
    fn xml(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
    let items = posts.into_iter().map(|p| format!("<item><title>{}</title><link>/post/{}</link><guid>/post/{}</guid><description>{}</description><author>u/{}</author><category>c/{}</category><pubDate>{}</pubDate></item>", xml(&p.title), p.id, p.id, xml(&p.body), xml(&p.author), xml(&p.community), p.created_at.to_rfc2822())).collect::<String>();
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Swartzit</title><description>Public discussions for communities that belong to their members.</description><link>/</link>{items}</channel></rss>"
    );
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "application/rss+xml; charset=utf-8",
        )],
        body,
    )
        .into_response())
}
async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}

fn spawn_maintenance(db: SqlitePool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        // Do not make startup wait on housekeeping. The first tick is consumed
        // here so cleanup never competes with the first request after launch.
        interval.tick().await;
        loop {
            interval.tick().await;
            for (label, statement) in [
                (
                    "sessions",
                    "DELETE FROM sessions WHERE julianday(expires_at) <= julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                ),
                (
                    "view visits",
                    "DELETE FROM post_view_visits WHERE julianday(started_at) < julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'))",
                ),
                (
                    "ip activity",
                    "DELETE FROM ip_activity WHERE julianday(created_at) < julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-7 days'))",
                ),
                (
                    "content runner logs",
                    "DELETE FROM content_runner_runs WHERE finished_at IS NOT NULL AND julianday(finished_at) < julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||(SELECT retention_days FROM content_runners WHERE id=content_runner_runs.runner_id)||' days'))",
                ),
            ] {
                if let Err(error) = sqlx::query(statement).execute(&db).await {
                    tracing::warn!(%error, maintenance = label, "periodic maintenance failed");
                }
            }
            if let Err(error) = admin::process_media_replication_jobs(&db).await {
                tracing::warn!(%error, maintenance = "media replication", "periodic maintenance failed");
            }
            if let Err(error) = sqlx::query("UPDATE content_runner_runs SET status=CASE WHEN control_request='pause' THEN 'paused' WHEN control_request='cancel' THEN 'cancelled' ELSE 'failed' END, finished_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), error=CASE WHEN control_request='pause' THEN 'Worker lease expired while pause was requested' WHEN control_request='cancel' THEN 'Worker lease expired while cancellation was requested' ELSE 'Worker lease expired' END, detail=CASE WHEN control_request IN ('pause','cancel') AND json_type(detail,'$.checkpoint') IS NOT NULL THEN json_object('reaped', json('true'), 'checkpoint', json_extract(detail,'$.checkpoint')) ELSE json_object('reaped', json('true')) END, progress_phase=CASE WHEN control_request='pause' THEN 'paused' WHEN control_request='cancel' THEN 'cancelled' ELSE 'failed' END, eta_seconds=NULL, progress_updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE status='running' AND julianday(COALESCE(progress_updated_at, started_at)) < julianday(strftime('%Y-%m-%dT%H:%M:%fZ','now','-2 hours'))").execute(&db).await {
                tracing::warn!(%error, maintenance = "content runner leases", "periodic maintenance failed");
            }
        }
    });
}

/// The only requests answered without a session: health probes, and creating an
/// account or signing in. Everything else is denied by `require_session`.
fn is_public_route(method: &Method, route: &str) -> bool {
    matches!(
        (method.as_str(), route),
        ("GET" | "HEAD", "/health" | "/ready") | ("POST", "/api/accounts" | "/api/sessions")
    )
}

/// Requires a signed-in session for every request outside `is_public_route`.
/// Handlers still make their own suspension, ownership and admin checks.
async fn require_session(
    State(db): State<SqlitePool>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let public = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|route| is_public_route(request.method(), route.as_str()));
    if public {
        return Ok(next.run(request).await);
    }
    let headers = request.headers().clone();
    authenticated_author(&headers, &db).await?;
    let mut response = next.run(request).await;
    // Media handlers mark immutable files `public`; shared caches must not
    // keep a copy that needs a session.
    let private = response
        .headers()
        .get("cache-control")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("public"))
        .and_then(|rest| format!("private{rest}").parse().ok());
    if let Some(value) = private {
        response.headers_mut().insert("cache-control", value);
    }
    Ok(response)
}

fn app(db: SqlitePool) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/.well-known/nodeinfo", get(nodeinfo))
        .route("/api/accounts", post_method(signup))
        .route("/api/sessions", post_method(login).delete(logout))
        .route("/api/me", get(me).delete(delete_account))
        .route("/api/me/profile", get(my_profile).post(update_profile))
        .route(
            "/api/me/post-preferences",
            get(my_post_preferences).post(update_post_preferences),
        )
        .route("/api/users/{handle}", get(user_profile))
        .route("/api/bookmarks", get(bookmarks::list))
        .route("/api/bookmark-tags", get(bookmarks::tags))
        .route(
            "/api/posts/{id}/bookmark-tags",
            post_method(bookmarks::set_tags),
        )
        .route("/api/bookmarks/status", get(bookmarks::batch_status))
        .route(
            "/api/bookmarks/import-x",
            post_method(bookmarks::import_x_source),
        )
        .route(
            "/api/bookmark-folders",
            get(bookmarks::folders).post(bookmarks::create_folder),
        )
        .route(
            "/api/bookmark-folders/import-path",
            post_method(bookmarks::import_folder_path),
        )
        .route(
            "/api/bookmark-folders/{id}",
            post_method(bookmarks::rename_folder).delete(bookmarks::delete_folder),
        )
        .route(
            "/api/posts/{id}/bookmark",
            get(bookmarks::status)
                .post(bookmarks::save)
                .delete(bookmarks::remove),
        )
        .route("/api/admin/overview", get(admin_overview))
        .route("/api/admin/uptime", get(admin_uptime))
        .route(
            "/api/admin/settings",
            get(admin::settings).post(admin::update_settings),
        )
        .route("/api/adsense/config", get(admin::adsense_config))
        .route("/api/bible/config", get(admin::bible_config))
        .route("/api/admin/storage", get(admin::storage))
        .route("/api/admin/moderation", get(admin::moderation))
        .route(
            "/api/admin/moderation/{id}",
            post_method(admin::decide_moderation),
        )
        .route(
            "/api/admin/moderation-history",
            get(admin::moderation_history),
        )
        .route("/api/activity", get(activity))
        .route("/api/subscriptions", get(subscriptions))
        .route(
            "/api/x-author-subscriptions",
            get(x_author_subscriptions)
                .post(follow_x_author)
                .delete(unfollow_x_author),
        )
        .route("/api/buddies", get(buddy_list))
        .route("/api/buddies/feed", get(buddies_feed))
        .route(
            "/api/me/like-sharing",
            get(my_like_sharing).post(update_like_sharing),
        )
        .route(
            "/api/me/like-sharing/audience/{handle}",
            post_method(add_like_share_recipient).delete(remove_like_share_recipient),
        )
        .route(
            "/api/buddies/{handle}",
            post_method(follow_buddy).delete(unfollow_buddy),
        )
        .route("/api/buddies/{handle}/pin", post_method(pin_buddy))
        .route("/api/admin/logs", get(admin::logs))
        .route("/api/admin/users", get(admin::users))
        .route(
            "/api/admin/invites",
            get(invites::list).post(invites::create),
        )
        .route(
            "/api/admin/invites/{id}",
            axum::routing::delete(invites::withdraw),
        )
        .route(
            "/api/admin/users/{id}/revoke-sessions",
            post_method(admin::revoke),
        )
        .route("/api/admin/content", get(admin::content))
        .route(
            "/api/admin/posts/{id}/remove",
            post_method(admin::remove_post),
        )
        .route("/api/admin/comments", get(admin::comments))
        .route("/api/admin/reports", get(admin::reports))
        .route(
            "/api/admin/communities/{slug}/app",
            post_method(admin::set_community_app_visibility),
        )
        .route(
            "/api/admin/rating-reviews",
            get(rating_reviews::list).post(rating_reviews::propose),
        )
        .route(
            "/api/admin/rating-reviews/candidates",
            get(rating_reviews::candidates),
        )
        .route(
            "/api/admin/rating-reviews/training",
            get(rating_reviews::training),
        )
        .route(
            "/api/admin/rating-reviews/{id}/decision",
            post_method(rating_reviews::decide),
        )
        .route(
            "/api/admin/reports/{id}/resolve",
            post_method(admin::resolve),
        )
        .route("/api/admin/analytics", get(admin::analytics))
        .route(
            "/api/admin/security",
            get(admin::security).post(admin::block_ip),
        )
        .route(
            "/api/admin/security/{id}",
            axum::routing::delete(admin::unblock_ip),
        )
        .route(
            "/api/admin/crawler-jobs",
            get(admin::crawler_jobs).post(admin::create_crawler_job),
        )
        .route(
            "/api/admin/crawler-jobs/{id}/toggle",
            post_method(admin::toggle_crawler_job),
        )
        .route(
            "/api/admin/crawler-jobs/{id}/run-now",
            post_method(admin::run_crawler_job_now),
        )
        .route(
            "/api/admin/crawler-jobs/{id}",
            axum::routing::delete(admin::delete_crawler_job),
        )
        .route("/api/admin/crawler-runs", get(admin::crawler_runs))
        .route(
            "/api/admin/crawler-jobs/{id}/claim",
            post_method(admin::claim_crawler_job),
        )
        .route(
            "/api/admin/crawler-runs/{run_id}/complete",
            post_method(admin::complete_crawler_job),
        )
        .route(
            "/api/admin/content-runners",
            get(admin::content_runners).post(admin::create_content_runner),
        )
        .route(
            "/api/admin/content-runners/source-status",
            post_method(admin::content_runner_source_status),
        )
        .route(
            "/api/admin/content-runners/{id}",
            get(admin::content_runner)
                .post(admin::update_content_runner)
                .delete(admin::delete_content_runner),
        )
        .route(
            "/api/admin/content-runners/{id}/toggle",
            post_method(admin::toggle_content_runner),
        )
        .route(
            "/api/admin/content-runners/{id}/enabled",
            post_method(admin::set_content_runner_enabled),
        )
        .route(
            "/api/admin/content-runners/{id}/run-now",
            post_method(admin::run_content_runner_now),
        )
        .route(
            "/api/admin/content-runners/{id}/test",
            post_method(admin::test_content_runner),
        )
        .route(
            "/api/admin/content-runners/{id}/archive",
            post_method(admin::archive_content_runner),
        )
        .route(
            "/api/admin/content-runners/{id}/claim",
            post_method(admin::claim_content_runner),
        )
        .route(
            "/api/admin/content-runner-runs/{run_id}/complete",
            post_method(admin::complete_content_runner),
        )
        .route(
            "/api/admin/content-runner-runs/{run_id}/progress",
            post_method(admin::update_content_runner_progress),
        )
        .route(
            "/api/admin/content-runner-runs/{run_id}/control",
            get(admin::content_runner_control_status).post(admin::content_runner_control),
        )
        .route(
            "/api/admin/content-runner-runs",
            get(admin::content_runner_runs),
        )
        .route(
            "/api/admin/content-runner-runs/{run_id}/replay",
            post_method(admin::replay_content_runner),
        )
        .route(
            "/api/admin/content-runners/publish",
            post_method(admin::publish_content_runner),
        )
        .route(
            "/api/admin/content-runners/media",
            post_method(admin::upload_content_runner_media)
                // Runner uploads are JSON-wrapped hex, so the request is
                // roughly twice the size of the original image. Keep this
                // larger limit scoped to the admin runner-media endpoint.
                .layer(DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        .route(
            "/api/admin/content-runners/media/raw",
            post_method(admin::upload_content_runner_media_raw)
                .layer(DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .route("/api/admin/media/test", post_method(admin::media_test))
        .route(
            "/api/admin/media/migrate",
            post_method(admin::media_migrate),
        )
        .route("/api/admin/media/verify", post_method(admin::media_verify))
        .route(
            "/api/admin/posts/{id}/content-rating",
            post_method(admin::set_post_content_rating),
        )
        .route(
            "/api/admin/media/cache/clear",
            post_method(admin::media_clear_cache),
        )
        .route(
            "/api/admin/media/{id}/share",
            post_method(admin::share_media).delete(admin::unshare_media),
        )
        .route("/api/admin/imports", post_method(imports::ingest))
        .route("/api/posts/cross-post", post_method(imports::cross_post))
        .route("/profile-images/{id}", get(profile_image))
        .route("/media/{id}", get(runner_media))
        .route("/media/{id}/{variant}", get(runner_media_variant))
        .route("/api/views", post_method(operations::view))
        .route("/api/posts", post_method(create_post).get(posts))
        .route(
            "/api/communities",
            post_method(create_community).get(communities),
        )
        .route("/api/communities/{slug}", get(community))
        .route(
            "/api/communities/{slug}/subscription",
            post_method(subscribe)
                .delete(unsubscribe)
                .get(subscription_status),
        )
        .route("/api/posts/{id}", get(post))
        .route(
            "/api/posts/{id}/pin",
            post_method(pin_profile_post).delete(unpin_profile_post),
        )
        .route("/api/home", get(home_feed))
        .route("/api/posts/{id}/comments", post_method(create_comment))
        .route("/api/posts/{id}/vote", post_method(vote))
        .route(
            "/api/posts/{id}/draw-feedback",
            get(draw_things_feedback_get).post(draw_things_feedback_submit),
        )
        .route("/api/posts/{id}/views", post_method(views::record))
        .route("/api/reports", post_method(report))
        .route("/api/media/upload", post_method(admin::upload_media))
        .route("/api/media", post_method(register_media))
        .route("/api/posts/{id}/media", post_method(attach_media))
        .route("/api/media/{id}", get(media))
        .route("/api/export", get(export))
        .route("/feed.xml", get(feed))
        // Outside every route, so a new route needs a session unless it is
        // added to `is_public_route`.
        .layer(axum::middleware::from_fn_with_state(
            db.clone(),
            require_session,
        ))
        .layer(axum::middleware::from_fn_with_state(
            db.clone(),
            operations::observe,
        ))
        .layer(cors)
        .with_state(db)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    STARTED_AT.set(Utc::now()).ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "swartzit_server=info".into()),
        )
        .init();
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required")?;
    let max_connections = std::env::var("SWARTZIT_DB_MAX_CONNECTIONS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(5)
        .clamp(1, 32);
    let db = crate::db::connect(&database_url, max_connections).await?;
    if std::env::args().any(|a| a == "--seed-communities") {
        let inserted = sqlx::raw_sql(include_str!("../starter-communities.sql"))
            .execute(&db)
            .await?
            .rows_affected();
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM communities")
            .fetch_one(&db)
            .await?;
        println!(
            "Starter communities ready: {total} total ({inserted} newly added). Existing communities preserved."
        );
        return Ok(());
    }
    if std::env::args().any(|a| a == "--bootstrap-admin") {
        let handle = std::env::var("ADMIN_HANDLE")
            .unwrap_or_else(|_| "techmore".into())
            .trim()
            .to_ascii_lowercase();
        let mut tx = crate::db::begin_immediate(&db).await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM authors WHERE handle = ?1 AND password_hash IS NOT NULL)",
        )
        .bind(&handle)
        .fetch_one(&mut *tx)
        .await?;
        if exists && std::env::var("RESET_ADMIN_PASSWORD").as_deref() != Ok("1") {
            sqlx::query("UPDATE authors SET is_admin = TRUE WHERE handle = ?1")
                .bind(&handle)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            log_event(
                &db,
                "info",
                "admin.promoted",
                serde_json::json!({"handle": handle}),
            )
            .await;
            println!(
                "Administrator ready: u/{handle}. Existing password preserved. Sign in at /login, then open /admin."
            );
            return Ok(());
        }
        let supplied = std::env::var("ADMIN_PASSWORD").ok();
        let password = supplied.clone().unwrap_or_else(|| {
            let mut bytes = [0u8; 24];
            rand::rng().fill_bytes(&mut bytes);
            hex::encode(bytes)
        });
        if !(12..=256).contains(&password.len())
            || !(3..=32).contains(&handle.len())
            || !handle
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("Invalid handle or password length".into());
        }
        let hash = hash_password(&password).map_err(|_| "could not hash administrator password")?;
        sqlx::query("INSERT INTO authors (handle, password_hash, is_admin) VALUES (?1, ?2, TRUE) ON CONFLICT (handle) DO UPDATE SET password_hash = EXCLUDED.password_hash, is_admin = TRUE")
            .bind(&handle).bind(hash).execute(&mut *tx).await?;
        sqlx::query(
            "DELETE FROM sessions WHERE author_id = (SELECT id FROM authors WHERE handle = ?1)",
        )
        .bind(&handle)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        log_event(
            &db,
            "info",
            "admin.bootstrapped",
            serde_json::json!({"handle": handle}),
        )
        .await;
        println!("Administrator account ready: u/{handle}");
        if supplied.is_none() {
            println!("Generated password (save now): {password}");
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--seed-demo") {
        seed(&db).await?;
        return Ok(());
    }
    if std::env::var("SWARTZIT_DISABLE_MAINTENANCE").as_deref() != Ok("1") {
        spawn_maintenance(db.clone());
    }
    let app = app(db.clone());
    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "Swartzit API listening");
    log_event(
        &db,
        "info",
        "server.started",
        serde_json::json!({"version": env!("CARGO_PKG_VERSION")}),
    )
    .await;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}
async fn seed(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = crate::db::begin_immediate(db).await?;
    // Serialize seed runs; starter list is idempotent so demo and
    // post-install seeding can coexist in any order.
    sqlx::raw_sql(include_str!("../starter-communities.sql"))
        .execute(&mut *tx)
        .await?;
    let demo_present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM posts WHERE title = 'What would an internet built for its communities look like?')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if demo_present {
        tx.commit().await?;
        tracing::info!("Seed skipped: demo discussions already exist");
        return Ok(());
    }
    sqlx::raw_sql(include_str!("../demo.sql"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!("Demo discussions created");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    /// Every path registered in `app`, read from its source so that a newly
    /// added route is covered without editing this test.
    fn registered_routes() -> Vec<String> {
        let source = include_str!("main.rs");
        let start = source.find("fn app(db: SqlitePool)").unwrap();
        let end = start + source[start..].find("#[tokio::main]").unwrap();
        let routes: Vec<String> = source[start..end]
            .split(".route(")
            .skip(1)
            .map(|rest| rest.split('"').nth(1).unwrap().to_owned())
            .collect();
        assert!(routes.len() > 90, "found only {} routes", routes.len());
        assert!(routes.iter().all(|route| route.starts_with('/')));
        routes
    }
    async fn serve(db: &SqlitePool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = app(db.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn every_route_requires_a_session_except_the_allowlist(db: SqlitePool) {
        let base = serve(&db).await;
        let client = reqwest::Client::new();
        let mut open = Vec::new();
        let mut routes = registered_routes();
        routes.push("/not-a-route".into());
        for route in &routes {
            let path = route
                .replace("{slug}", "general")
                .replace("{handle}", "alice")
                .replace("{variant}", "original")
                .replace("{id}", "1")
                .replace("{run_id}", "1");
            for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"] {
                let status = client
                    .request(method.parse().unwrap(), format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status();
                if status != StatusCode::UNAUTHORIZED {
                    open.push(format!("{method} {route}"));
                }
            }
        }
        assert_eq!(
            open,
            [
                "GET /health",
                "HEAD /health",
                "GET /ready",
                "HEAD /ready",
                "POST /api/accounts",
                "POST /api/sessions",
            ]
        );
    }
    /// An account with a live session. Returns its id and token.
    async fn signed_in(db: &SqlitePool, handle: &str, admin: bool) -> (i64, String) {
        let author: i64 =
            sqlx::query_scalar("INSERT INTO authors(handle,is_admin) VALUES (?1,?2) RETURNING id")
                .bind(handle)
                .bind(admin)
                .fetch_one(db)
                .await
                .unwrap();
        let token = hex::encode(Sha256::digest(handle.as_bytes()));
        sqlx::query("INSERT INTO sessions(token_hash,author_id,expires_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .bind(author)
            .execute(db)
            .await
            .unwrap();
        (author, token)
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn an_invited_account_can_be_created_and_signed_in(db: SqlitePool) {
        let base = serve(&db).await;
        let client = reqwest::Client::new();
        let (_, admin) = signed_in(&db, "owner", true).await;
        let invite: serde_json::Value = client
            .post(format!("{base}/api/admin/invites"))
            .bearer_auth(&admin)
            .json(&serde_json::json!({"note": "for alice"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let credentials = serde_json::json!({
            "handle": "alice", "password": "correct horse battery", "invite": invite["code"]
        });
        let created = client
            .post(format!("{base}/api/accounts"))
            .json(&credentials)
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let session: serde_json::Value = client
            .post(format!("{base}/api/sessions"))
            .json(&credentials)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = session["token"].as_str().unwrap();
        for path in [
            "/api/me",
            "/api/posts",
            "/api/communities",
            "/api/bible/config",
            "/api/export",
            "/feed.xml",
            "/.well-known/nodeinfo",
        ] {
            let response = client
                .get(format!("{base}{path}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let signed_out = client
            .delete(format!("{base}/api/sessions"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert!(signed_out.status().is_success());
        let after = client
            .get(format!("{base}/api/posts"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn accounts_need_an_unused_unexpired_invite(db: SqlitePool) {
        let base = serve(&db).await;
        let client = reqwest::Client::new();
        let (_, admin) = signed_in(&db, "owner", true).await;
        let (_, member) = signed_in(&db, "member", false).await;
        let invites = format!("{base}/api/admin/invites");
        let invite = async || -> serde_json::Value {
            let response = client
                .post(&invites)
                .bearer_auth(&admin)
                .json(&serde_json::json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            response.json().await.unwrap()
        };
        let join = async |handle: &str, invite: serde_json::Value| {
            client
                .post(format!("{base}/api/accounts"))
                .json(&serde_json::json!({
                    "handle": handle, "password": "correct horse battery", "invite": invite
                }))
                .send()
                .await
                .unwrap()
                .status()
        };

        // Without a real invite nobody gets in.
        let bare = client
            .post(format!("{base}/api/accounts"))
            .json(&serde_json::json!({"handle": "nobody", "password": "correct horse battery"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bare.status(), StatusCode::BAD_REQUEST);
        for code in ["", " ", "%", &"0".repeat(40)] {
            assert_eq!(join("nobody", code.into()).await, StatusCode::BAD_REQUEST);
        }

        // A taken handle does not spend the invite; a new account does.
        let first = invite().await;
        assert_eq!(
            join("member", first["code"].clone()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            join("alice", first["code"].clone()).await,
            StatusCode::CREATED
        );
        assert_eq!(
            join("bob", first["code"].clone()).await,
            StatusCode::BAD_REQUEST
        );

        // Two people racing for one invite: exactly one account.
        let raced = invite().await;
        let results = tokio::join!(
            join("racer_one", raced["code"].clone()),
            join("racer_two", raced["code"].clone())
        );
        assert_eq!(
            [results.0, results.1]
                .iter()
                .filter(|status| **status == StatusCode::CREATED)
                .count(),
            1
        );

        // Expired and withdrawn invites stop working.
        let late = invite().await;
        sqlx::query("UPDATE invites SET expires_at='2020-01-01T00:00:00.000Z' WHERE id=?1")
            .bind(late["id"].as_i64())
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            join("carol", late["code"].clone()).await,
            StatusCode::BAD_REQUEST
        );
        let gone = invite().await;
        let withdraw = async |id: &serde_json::Value, token: &str| {
            client
                .delete(format!("{invites}/{id}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status()
        };
        assert_eq!(withdraw(&gone["id"], &member).await, StatusCode::FORBIDDEN);
        assert_eq!(withdraw(&gone["id"], &admin).await, StatusCode::NO_CONTENT);
        assert_eq!(
            join("carol", gone["code"].clone()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            withdraw(&first["id"], &admin).await,
            StatusCode::NOT_FOUND,
            "a used invite is kept as a record"
        );

        // Only administrators manage invites, and codes are never shown again.
        for request in [
            client.get(&invites),
            client.post(&invites).json(&serde_json::json!({})),
        ] {
            let status = request.bearer_auth(&member).send().await.unwrap().status();
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let listed = client
            .get(&invites)
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(listed.contains("\"used_by\":\"alice\""), "{listed}");
        assert!(!listed.contains(first["code"].as_str().unwrap()));
        let joined: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authors WHERE handle IN ('nobody','bob','carol')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(joined, 0);
    }
    #[test]
    fn authentication_failures_are_401_not_400() {
        assert_eq!(
            ApiError::Unauthorized.into_response().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ApiError::Invalid("bad input").into_response().status(),
            StatusCode::BAD_REQUEST
        );
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn missing_malformed_and_expired_sessions_are_unauthorized(db: SqlitePool) {
        let author: i64 =
            sqlx::query_scalar("INSERT INTO authors(handle) VALUES ('alice') RETURNING id")
                .fetch_one(&db)
                .await
                .unwrap();
        let live = "a".repeat(64);
        let expired = "b".repeat(64);
        for (token, offset) in [(&live, "+1 hour"), (&expired, "-1 hour")] {
            sqlx::query("INSERT INTO sessions(token_hash,author_id,expires_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now',?3))")
                .bind(Sha256::digest(token.as_bytes()).to_vec())
                .bind(author)
                .bind(offset)
                .execute(&db)
                .await
                .unwrap();
        }
        let header = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", value.parse().unwrap());
            headers
        };
        assert_eq!(
            authenticated_author(&header(&format!("Bearer {live}")), &db)
                .await
                .unwrap(),
            author
        );
        for (name, headers) in [
            ("missing", HeaderMap::new()),
            ("wrong scheme", header(&format!("Basic {live}"))),
            ("malformed", header("Bearer not-a-token")),
            ("unknown", header(&format!("Bearer {}", "c".repeat(64)))),
            ("expired", header(&format!("Bearer {expired}"))),
        ] {
            let error = authenticated_author(&headers, &db).await.unwrap_err();
            assert!(
                matches!(error, ApiError::Unauthorized),
                "{name} token produced {error:?}"
            );
            assert_eq!(
                error.into_response().status(),
                StatusCode::UNAUTHORIZED,
                "{name} token"
            );
        }
    }
    #[test]
    fn password_hashes_from_argon2_0_5_still_verify() {
        // Produced by argon2 0.5.3 before the 0.6 upgrade. Existing accounts
        // must keep signing in without a rehash.
        const LEGACY: &str = "$argon2id$v=19$m=19456,t=2,p=1$5Ry2b6hdVWlGFvPuYQxVbA$lgZP0pBDhvRTIXwm0exVpFfCaHXKz3+Cs9gLF9jzyy0";
        assert!(verify_password("correct horse battery staple", LEGACY));
        assert!(!verify_password("correct horse battery stapl", LEGACY));
        assert!(!verify_password("", LEGACY));
        assert!(!verify_password(
            "correct horse battery staple",
            "not a phc string"
        ));
    }
    #[test]
    fn new_password_hashes_round_trip_with_fresh_salts() {
        let first = hash_password("correct horse battery staple").unwrap();
        let second = hash_password("correct horse battery staple").unwrap();
        assert!(
            first.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "unexpected parameters: {first}"
        );
        assert_ne!(first, second, "salts must be unique per hash");
        assert!(verify_password("correct horse battery staple", &first));
        assert!(verify_password("correct horse battery staple", &second));
        assert!(!verify_password("correct horse battery stapl", &first));
    }
    #[test]
    fn rejects_unbounded_pagination() {
        for page in [0, -1, 10001, i64::MAX] {
            assert!(
                FeedQuery {
                    page: Some(page),
                    ..Default::default()
                }
                .validate()
                .is_err()
            );
        }
        assert_eq!(FeedQuery::default().validate().unwrap(), 0);
        assert_eq!(
            FeedQuery {
                page: Some(2),
                ..Default::default()
            }
            .validate()
            .unwrap(),
            FEED_PAGE_SIZE
        );
    }
    #[test]
    fn normalizes_and_validates_x_author_handles() {
        assert_eq!(
            normalize_x_author_handle(" @Some_Person9 ").ok().as_deref(),
            Some("some_person9")
        );
        assert_eq!(normalize_x_author_handle("a").ok().as_deref(), Some("a"));
        for invalid in [
            "",
            "@",
            "@two words",
            "https://x.com/person",
            "a0123456789012345",
        ] {
            assert!(
                normalize_x_author_handle(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
    }
    #[test]
    fn defaults_missing_post_community_to_general() {
        let input: CreatePostRequest =
            serde_json::from_value(serde_json::json!({"title": "A link", "body": ""})).unwrap();
        assert_eq!(normalize_community_slug(&input.community), "general");
        assert_eq!(normalize_community_slug("  Ask "), "ask");
    }
    #[test]
    fn hides_x_rated_content_by_default_but_allows_explicit_opt_in() {
        assert!(FeedQuery::default().hide_r());
        assert!(
            !FeedQuery {
                hide_r: Some(false),
                ..Default::default()
            }
            .hide_r()
        );
        assert!(FeedQuery::default().hide_x());
        assert!(
            FeedQuery {
                hide_x: Some(true),
                ..Default::default()
            }
            .hide_x()
        );
        assert!(
            !FeedQuery {
                hide_x: Some(false),
                ..Default::default()
            }
            .hide_x()
        );
    }
    #[test]
    fn validates_exact_rating_filters() {
        for ratings in ["r", "x", "rx"] {
            assert!(
                FeedQuery {
                    ratings: Some(ratings.to_string()),
                    ..Default::default()
                }
                .validate()
                .is_ok()
            );
        }
        assert!(
            FeedQuery {
                ratings: Some("general".to_string()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn bounds_search_input() {
        assert!(
            FeedQuery {
                q: Some("x".repeat(201)),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn content_ratings_are_normalized_and_bounded() {
        assert_eq!(validate_content_rating(None).unwrap(), "general");
        assert_eq!(validate_content_rating(Some(" R ")).unwrap(), "r");
        assert_eq!(validate_content_rating(Some("x")).unwrap(), "x");
        assert!(validate_content_rating(Some("nsfw")).is_err());
    }
    #[test]
    fn an_admin_rating_correction_is_gated_and_keeps_provenance() {
        // The correction endpoint is the only way to change a rating after the
        // fact, so it must be admin-only: any signed-in author must not be able
        // to reach it.
        let source = include_str!("admin.rs");
        let handler = source
            .split("pub async fn set_post_content_rating")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("set_post_content_rating handler is present");
        assert!(
            handler.contains("require_admin(&headers, &db).await?"),
            "the handler must check admin before touching a post"
        );
        // It records who changed it and that a human did, rather than leaving
        // the post looking uploader- or classifier-rated after a correction.
        assert!(handler.contains("content_rating_source = 'moderator'"));
        assert!(handler.contains("admin.content_rating_corrected"));
        // The rating is what the feed's hide filters read, so a correction has to
        // bump the update time; the original value is logged, not discarded.
        assert!(handler.contains("content_rating_updated_at = strftime("));
        assert!(handler.contains("\"from\": previous"));
        // It must not quietly publish or unpublish a post as a side effect.
        assert!(!handler.contains("moderation_status"));
        // And it reuses the uploader's validator, so an admin cannot set a
        // value the column's CHECK constraint would reject.
        assert!(handler.contains("validate_content_rating("));
    }
    #[test]
    fn the_rating_correction_route_is_registered() {
        assert!(include_str!("main.rs").contains("\"/api/admin/posts/{id}/content-rating\""));
    }
    #[test]
    fn draw_things_feedback_accepts_optional_dimensions() {
        let valid = DrawThingsFeedbackRequest {
            overall: 5,
            prompt_match: Some(4),
            natural_color: None,
            realism: Some(3),
            likeness: None,
            composition: Some(4),
            detail: Some(5),
        };
        assert!(validate_draw_things_feedback(&valid).is_ok());
        assert!(
            validate_draw_things_feedback(&DrawThingsFeedbackRequest {
                overall: 0,
                ..valid
            })
            .is_err()
        );
    }
    #[test]
    fn database_error_does_not_expose_details() {
        assert_eq!(
            ApiError::Database(sqlx::Error::RowNotFound)
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn media_tabs_filter_a_community_to_videos_or_audio(db: SqlitePool) {
        let author: i64 =
            sqlx::query_scalar("INSERT INTO authors(handle) VALUES ('alice') RETURNING id")
                .fetch_one(&db)
                .await
                .unwrap();
        sqlx::query("INSERT INTO communities(slug,name) VALUES ('speeches','Speeches')")
            .execute(&db)
            .await
            .unwrap();
        for (title, provider, media) in [
            ("a speech", Some("youtube"), "[]"),
            (
                "a clip",
                Some("x"),
                r#"[{"kind":"video","src":"https://video.twimg.com/a.mp4"}]"#,
            ),
            (
                "an episode",
                Some("rss"),
                r#"[{"kind":"audio","src":"https://cdn.example.org/a.mp3"}]"#,
            ),
            ("a photo", Some("x"), r#"["https://pbs.twimg.com/a.jpg"]"#),
            ("a note", None, "[]"),
        ] {
            let id: i64 = sqlx::query_scalar("INSERT INTO posts(community_id,author_id,title,moderation_status) SELECT id, ?1, ?2, 'approved' FROM communities WHERE slug = 'speeches' RETURNING id")
                .bind(author)
                .bind(title)
                .fetch_one(&db)
                .await
                .unwrap();
            if let Some(provider) = provider {
                sqlx::query("INSERT INTO external_posts(post_id,provider,source_url,source_author,observed_at,media) VALUES (?1,?2,'https://example.org/' || ?1,'someone','2026-01-01T00:00:00Z',?3)")
                    .bind(id)
                    .bind(provider)
                    .bind(media)
                    .execute(&db)
                    .await
                    .unwrap();
            }
        }
        let feed = |media: Option<&str>| {
            let db = db.clone();
            let media = media.map(str::to_owned);
            async move {
                let Json(value) = posts(
                    State(db),
                    HeaderMap::new(),
                    Query(FeedQuery {
                        community: Some("speeches".into()),
                        media,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
                let mut titles: Vec<String> = value["posts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["title"].as_str().unwrap().to_owned())
                    .collect();
                titles.sort();
                titles
            }
        };
        assert_eq!(feed(Some("video")).await, ["a clip", "a speech"]);
        assert_eq!(feed(Some("audio")).await, ["an episode"]);
        assert_eq!(feed(None).await.len(), 5);
        assert!(
            posts(
                State(db.clone()),
                HeaderMap::new(),
                Query(FeedQuery {
                    media: Some("gif".into()),
                    ..Default::default()
                })
            )
            .await
            .is_err()
        );
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn app_clients_receive_only_app_visible_general_posts(db: SqlitePool) {
        let author: i64 =
            sqlx::query_scalar("INSERT INTO authors(handle) VALUES ('alice') RETURNING id")
                .fetch_one(&db)
                .await
                .unwrap();
        for (slug, visible) in [("faith", 1), ("glam", 0)] {
            sqlx::query("INSERT INTO communities(slug,name,app_visible) VALUES (?1,?1,?2)")
                .bind(slug)
                .bind(visible)
                .execute(&db)
                .await
                .unwrap();
        }
        let mut ids = std::collections::HashMap::new();
        for (slug, title, rating) in [
            ("faith", "faith-general", "general"),
            ("faith", "faith-x", "x"),
            ("faith", "faith-r", "r"),
            ("glam", "glam-general", "general"),
        ] {
            let id: i64 = sqlx::query_scalar("INSERT INTO posts(community_id,author_id,title,moderation_status,content_rating) SELECT id, ?2, ?3, 'approved', ?4 FROM communities WHERE slug = ?1 RETURNING id")
                .bind(slug)
                .bind(author)
                .bind(title)
                .bind(rating)
                .fetch_one(&db)
                .await
                .unwrap();
            ids.insert(title, id);
        }
        let titles = |value: serde_json::Value| -> Vec<String> {
            value["posts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["title"].as_str().unwrap().to_owned())
                .collect()
        };
        let feed = |community: &str,
                    client: Option<&str>,
                    hide_r: Option<bool>,
                    hide_x: Option<bool>| FeedQuery {
            community: Some(community.to_owned()),
            client: client.map(str::to_owned),
            hide_r,
            hide_x,
            ..Default::default()
        };
        // Apps get general posts only, even when they ask for mature ones.
        let Json(app) = posts(
            State(db.clone()),
            HeaderMap::new(),
            Query(feed("faith", Some("app"), Some(false), Some(false))),
        )
        .await
        .unwrap();
        assert_eq!(titles(app), ["faith-general"]);
        let Json(app) = posts(
            State(db.clone()),
            HeaderMap::new(),
            Query(feed("glam", Some("app"), None, None)),
        )
        .await
        .unwrap();
        assert!(titles(app).is_empty(), "glam is not app-visible");
        // The website is unchanged.
        let Json(web) = posts(
            State(db.clone()),
            HeaderMap::new(),
            Query(feed("glam", None, None, None)),
        )
        .await
        .unwrap();
        assert_eq!(titles(web), ["glam-general"]);
        assert!(
            posts(
                State(db.clone()),
                HeaderMap::new(),
                Query(FeedQuery {
                    client: Some("app".into()),
                    ratings: Some("x".into()),
                    ..Default::default()
                })
            )
            .await
            .is_err()
        );
        assert!(
            posts(
                State(db.clone()),
                HeaderMap::new(),
                Query(FeedQuery {
                    client: Some("tv".into()),
                    ..Default::default()
                })
            )
            .await
            .is_err()
        );
        // Opening a single post follows the same rule.
        let open = |id: i64, client: Option<&str>| {
            post(
                State(db.clone()),
                HeaderMap::new(),
                Path(id.to_string()),
                Query(ClientQuery {
                    client: client.map(str::to_owned),
                }),
            )
        };
        assert!(open(ids["faith-general"], Some("app")).await.is_ok());
        assert!(matches!(
            open(ids["glam-general"], Some("app")).await,
            Err(ApiError::Missing)
        ));
        assert!(matches!(
            open(ids["faith-x"], Some("app")).await,
            Err(ApiError::Missing)
        ));
        assert!(open(ids["glam-general"], None).await.is_ok());
    }
    #[sqlx::test(migrations = "./sqlite-migrations")]
    async fn people_can_delete_their_own_account(db: SqlitePool) {
        let hash = hash_password("correct horse battery staple").unwrap();
        let author: i64 = sqlx::query_scalar("INSERT INTO authors(handle,password_hash,display_name,bio) VALUES ('alice',?1,'Alice','Hello') RETURNING id")
            .bind(&hash)
            .fetch_one(&db)
            .await
            .unwrap();
        let token = "d".repeat(64);
        sqlx::query("INSERT INTO sessions(token_hash,author_id,expires_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .bind(author)
            .execute(&db)
            .await
            .unwrap();
        let post_id: i64 = sqlx::query_scalar("INSERT INTO posts(community_id,author_id,title,moderation_status) SELECT id, ?1, 'Mine', 'approved' FROM communities WHERE slug = 'general' RETURNING id")
            .bind(author)
            .fetch_one(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO comments(post_id,author_id,body,moderation_status) VALUES (?1,?2,'my comment','approved')")
            .bind(post_id)
            .bind(author)
            .execute(&db)
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let wrong = delete_account(
            State(db.clone()),
            headers.clone(),
            Json(DeleteAccountRequest {
                password: "nope".into(),
            }),
        )
        .await;
        assert!(matches!(wrong, Err(ApiError::Invalid(_))));
        let status = delete_account(
            State(db.clone()),
            headers.clone(),
            Json(DeleteAccountRequest {
                password: "correct horse battery staple".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (handle, password, name, deleted): (String, Option<String>, String, Option<String>) =
            sqlx::query_as(
                "SELECT handle, password_hash, display_name, deleted_at FROM authors WHERE id = ?1",
            )
            .bind(author)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(handle, format!("deleted-{author}"));
        assert!(password.is_none() && name.is_empty() && deleted.is_some());
        let sessions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE author_id = ?1")
                .bind(author)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(sessions, 0);
        let status: String =
            sqlx::query_scalar("SELECT moderation_status FROM posts WHERE id = ?1")
                .bind(post_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(status, "rejected");
        let body: String = sqlx::query_scalar("SELECT body FROM comments WHERE author_id = ?1")
            .bind(author)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(body, "[deleted]");
        // The old session no longer works.
        assert!(matches!(
            authenticated_author(&headers, &db).await,
            Err(ApiError::Unauthorized)
        ));
    }
}
