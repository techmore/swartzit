//! Single-use invites. An administrator creates one, shares the code, and it
//! creates exactly one account before it expires.
use super::*;

const VALID_DAYS: i64 = 7;
const NOTE_MAX: usize = 100;
const REFUSED: &str = "This invite is not valid. It may have expired or already been used";

#[derive(Deserialize)]
pub struct CreateInvite {
    #[serde(default)]
    note: String,
}
#[derive(Serialize)]
pub struct CreatedInvite {
    id: i64,
    /// Shown once: only its hash is stored.
    code: String,
    expires_at: String,
}
#[derive(Serialize, FromRow)]
pub struct Invite {
    id: i64,
    note: String,
    created_by: Option<String>,
    created_at: String,
    expires_at: String,
    used_by: Option<String>,
    used_at: Option<String>,
    expired: bool,
}

fn code_hash(code: &str) -> Vec<u8> {
    Sha256::digest(code.trim().to_ascii_lowercase().as_bytes()).to_vec()
}

/// Refuses early, before the cost of hashing a password.
pub async fn check(db: &SqlitePool, code: &str) -> Result<(), ApiError> {
    if code.trim().is_empty() {
        return Err(ApiError::Invalid(
            "An invite is needed to create an account",
        ));
    }
    let open: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM invites WHERE code_hash=?1 AND used_at IS NULL AND julianday(expires_at)>julianday('now'))")
        .bind(code_hash(code))
        .fetch_one(db)
        .await?;
    if open {
        Ok(())
    } else {
        Err(ApiError::Invalid(REFUSED))
    }
}

/// Spends the invite and creates the account together. If either cannot happen,
/// neither does, so a taken handle does not use up the invite.
pub async fn redeem(
    db: &SqlitePool,
    code: &str,
    handle: &str,
    password_hash: &str,
) -> Result<(), ApiError> {
    let mut tx = crate::db::begin_immediate(db).await?;
    let invite: Option<i64> = sqlx::query_scalar("UPDATE invites SET used_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE code_hash=?1 AND used_at IS NULL AND julianday(expires_at)>julianday('now') RETURNING id")
        .bind(code_hash(code))
        .fetch_optional(&mut *tx)
        .await?;
    let Some(invite) = invite else {
        return Err(ApiError::Invalid(REFUSED));
    };
    let author: Option<i64> = sqlx::query_scalar("INSERT INTO authors (handle, password_hash) VALUES (?1, ?2) ON CONFLICT (handle) DO NOTHING RETURNING id")
        .bind(handle)
        .bind(password_hash)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(author) = author else {
        return Err(ApiError::Invalid("That handle is already in use"));
    };
    sqlx::query("UPDATE invites SET used_by=?2 WHERE id=?1")
        .bind(invite)
        .bind(author)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn list(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<Vec<Invite>>, ApiError> {
    require_admin(&headers, &db).await?;
    Ok(Json(
        sqlx::query_as("SELECT i.id,i.note,c.handle AS created_by,i.created_at,i.expires_at,u.handle AS used_by,i.used_at,(i.used_at IS NULL AND julianday(i.expires_at)<=julianday('now')) AS expired FROM invites i LEFT JOIN authors c ON c.id=i.created_by LEFT JOIN authors u ON u.id=i.used_by ORDER BY i.id DESC LIMIT 50")
            .fetch_all(&db)
            .await?,
    ))
}

pub async fn create(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Json(input): Json<CreateInvite>,
) -> Result<(StatusCode, Json<CreatedInvite>), ApiError> {
    let actor = require_admin(&headers, &db).await?;
    let note = input.note.trim();
    if note.chars().count() > NOTE_MAX {
        return Err(ApiError::Invalid("Notes are limited to 100 characters"));
    }
    let mut bytes = [0u8; 20];
    rand::rng().fill_bytes(&mut bytes);
    let code = hex::encode(bytes);
    let (id, expires_at): (i64, String) = sqlx::query_as("INSERT INTO invites (code_hash,note,created_by,expires_at) VALUES (?1,?2,?3,strftime('%Y-%m-%dT%H:%M:%fZ','now',?4)) RETURNING id,expires_at")
        .bind(code_hash(&code))
        .bind(note)
        .bind(actor)
        .bind(format!("+{VALID_DAYS} days"))
        .fetch_one(&db)
        .await?;
    log_event(
        &db,
        "info",
        "admin.invite_created",
        serde_json::json!({"actor_id": actor, "invite_id": id}),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(CreatedInvite {
            id,
            code,
            expires_at,
        }),
    ))
}

/// Withdraws an invite nobody has used. Used ones stay as a record.
pub async fn withdraw(
    State(db): State<SqlitePool>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let actor = require_admin(&headers, &db).await?;
    let removed = sqlx::query("DELETE FROM invites WHERE id=?1 AND used_at IS NULL")
        .bind(id)
        .execute(&db)
        .await?
        .rows_affected();
    if removed == 0 {
        return Err(ApiError::Missing);
    }
    log_event(
        &db,
        "info",
        "admin.invite_withdrawn",
        serde_json::json!({"actor_id": actor, "invite_id": id}),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
