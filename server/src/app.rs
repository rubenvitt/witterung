//! Shared application state: configuration, database, OIDC client.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::auth::oidc::OidcClient;
use crate::auth::{self, Principal};
use crate::config::Config;
use crate::db::{self, SessionOwner};
use crate::error::{AppError, AppResult};

#[derive(Clone)]
pub struct App {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    db: Mutex<Connection>,
    oidc: Option<Arc<OidcClient>>,
    http: reqwest::Client,
    decisions: crate::decide::DecisionCache,
    radar: crate::radar::RadarCache,
    apns: Option<crate::live::Apns>,
}

/// A freshly created session; `id` goes into the cookie.
pub struct NewSession {
    pub id: String,
}

/// A valid session; `renewed_until` is set when its expiry was extended
/// (the cookie must then be sent again).
pub struct SessionAuth {
    pub principal: Principal,
    pub renewed_until: Option<i64>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl App {
    pub fn open(config: Config, http: reqwest::Client) -> anyhow::Result<Self> {
        let conn = db::open(&config.db_path())?;
        let oidc = config.oidc.clone().map(|oidc| {
            Arc::new(OidcClient::new(
                oidc,
                config.oidc_redirect_uri(),
                &config.session_secret,
                http.clone(),
            ))
        });
        let apns = config
            .apns
            .clone()
            .map(crate::live::Apns::new)
            .transpose()
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            inner: Arc::new(Inner {
                apns,
                config,
                db: Mutex::new(conn),
                oidc,
                http,
                decisions: Default::default(),
                radar: Default::default(),
            }),
        })
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub fn oidc(&self) -> Option<&Arc<OidcClient>> {
        self.inner.oidc.as_ref()
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.inner.http
    }

    /// Cached Jev answers (`decide.rs`).
    pub fn decisions(&self) -> &crate::decide::DecisionCache {
        &self.inner.decisions
    }

    /// Radar and warning images (`radar.rs`).
    pub fn radar(&self) -> &crate::radar::RadarCache {
        &self.inner.radar
    }

    /// APNs for Live Activities; `None` without credentials.
    pub fn apns(&self) -> Option<&crate::live::Apns> {
        self.inner.apns.as_ref()
    }

    /// Runs `f` with the database on the blocking pool, in a `sqlite`
    /// span that names the calling line (the closures have no other name).
    #[track_caller]
    pub fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> impl std::future::Future<Output = AppResult<T>> + Send + 'static {
        let inner = self.inner.clone();
        let caller = std::panic::Location::caller();
        let span = tracing::info_span!(
            "sqlite",
            otel.kind = "client",
            db.system.name = "sqlite",
            code.file.path = caller.file(),
            code.line.number = caller.line(),
            otel.status_code = tracing::field::Empty,
        );
        async move {
            let task_span = span.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _entered = task_span.enter();
                let conn = inner.db.lock().unwrap_or_else(|e| e.into_inner());
                f(&conn)
            })
            .await
            .map_err(|e| AppError::Internal(e.into()))?;
            if let Err(e) = &result {
                crate::telemetry::record_error(&span, &e.to_string());
            }
            result.map_err(AppError::Internal)
        }
    }

    fn session_key(&self) -> &[u8] {
        self.inner.config.session_secret.as_bytes()
    }

    pub async fn create_session(&self, owner: SessionOwner) -> AppResult<NewSession> {
        let id = auth::random_secret();
        let hash = auth::session_hash(self.session_key(), &id);
        let now = now_ms();
        let expires_at = now + auth::SESSION_TTL_MS;
        self.blocking(move |conn| {
            db::purge_expired_sessions(conn, now)?;
            db::insert_session(conn, &hash, &owner, now, expires_at)
        })
        .await?;
        Ok(NewSession { id })
    }

    /// Looks up a session by its raw ID and extends it (sliding expiry).
    pub async fn authenticate_session(&self, raw: &str) -> AppResult<Option<SessionAuth>> {
        let hash = auth::session_hash(self.session_key(), raw);
        let now = now_ms();
        self.blocking(move |conn| {
            let Some(session) = db::find_session(conn, &hash, now)? else {
                return Ok(None);
            };
            let renewed_until = if now - session.last_seen_at >= auth::SESSION_RENEW_AFTER_MS {
                let expires_at = now + auth::SESSION_TTL_MS;
                db::extend_session(conn, &hash, now, expires_at)?;
                Some(expires_at)
            } else {
                None
            };
            Ok(Some(SessionAuth {
                principal: Principal::Session(session.owner),
                renewed_until,
            }))
        })
        .await
    }

    /// Keyed hash for stored secrets (sessions, device tokens, codes).
    pub fn secret_hash(&self, secret: &str) -> String {
        auth::session_hash(self.session_key(), secret)
    }

    pub async fn authenticate_device(&self, token: &str) -> AppResult<Option<db::Device>> {
        let hash = self.secret_hash(token);
        let now = now_ms();
        self.blocking(move |conn| db::device_by_token(conn, &hash, now))
            .await
    }

    pub async fn end_session(&self, raw: &str) -> AppResult<()> {
        let hash = auth::session_hash(self.session_key(), raw);
        self.blocking(move |conn| db::delete_session(conn, &hash))
            .await
    }
}
