use super::{Gateway, http_error, now_iso, now_ms};
use crate::companion_access::{Device, Invitation, hash, new_token};
use axum::{
    Json,
    body::to_bytes,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout};
use uuid::Uuid;

const DEVICE_SECONDS: u64 = 90 * 86_400;

pub(super) struct Pairing {
    pub(super) invitation: Option<Invitation>,
    // The production gateway keeps the deployed invitation directory, so a
    // link issued by `remote:pair` can be claimed on demand and paired
    // devices are persisted into the stored remote-access.json. The preview
    // claims its single invitation at startup and keeps devices in the
    // private revocation log.
    pub(super) directory: Option<PathBuf>,
    attempts: u8,
    reset_at: Instant,
}

impl Pairing {
    pub(super) fn new(invitation: Option<Invitation>, directory: Option<PathBuf>) -> Self {
        Self {
            invitation,
            directory,
            attempts: 0,
            reset_at: Instant::now(),
        }
    }

    fn admit(&mut self) -> bool {
        // A single bucket keeps memory bounded and does not trust proxy identity headers.
        let now = Instant::now();
        if now >= self.reset_at {
            self.reset_at = now + Duration::from_secs(60);
            self.attempts = 0;
        }
        if self.attempts >= 10 {
            return false;
        }
        self.attempts += 1;
        true
    }

    /// The currently claimable invitation: the startup claim first, then the
    /// production invitation file on demand, the way the deployed pair
    /// endpoint consumes whatever `remote:pair` issued last.
    fn current_invitation(
        &mut self,
        access: &crate::companion_access::AccessState,
    ) -> Option<Invitation> {
        if self.invitation.is_none()
            && let Some(directory) = &self.directory
        {
            self.invitation = access.claim_invitation(directory).ok();
        }
        self.invitation.clone()
    }
}

#[derive(Deserialize)]
struct PairRequest {
    token: String,
    name: Option<String>,
}

pub(super) async fn pair(State(gateway): State<Arc<Gateway>>, request: Request) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    if gateway
        .access
        .lock()
        .unwrap()
        .check_origin(request.headers(), true)
        .is_err()
    {
        return http_error(StatusCode::FORBIDDEN, "Invalid origin");
    }
    let Some(pairing) = gateway
        .pairing
        .as_ref()
        .filter(|_| request.uri().query().is_none())
    else {
        return http_error(StatusCode::NOT_FOUND, "Unknown endpoint");
    };
    if !pairing.lock().unwrap().admit() {
        return http_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pairing attempts. Wait one minute.",
        );
    }
    let json_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
    if !json_type {
        return http_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Use application/json");
    }
    let Ok(Ok(bytes)) = timeout(Duration::from_secs(5), to_bytes(request.into_body(), 4096)).await
    else {
        return http_error(StatusCode::BAD_REQUEST, "Invalid pairing body");
    };
    let Ok(input) = serde_json::from_slice::<PairRequest>(&bytes) else {
        return http_error(StatusCode::BAD_REQUEST, "Invalid pairing body");
    };
    tokio::task::spawn_blocking(move || complete(&gateway, input))
        .await
        .unwrap_or_else(|_| {
            http_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not issue a device credential",
            )
        })
}

fn complete(gateway: &Gateway, input: PairRequest) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    let mut pairing = gateway.pairing.as_ref().unwrap().lock().unwrap();
    let now = now_ms();
    let invitation = pairing.current_invitation(&gateway.access.lock().unwrap());
    if !invitation
        .as_ref()
        .is_some_and(|invite| invite.matches(&input.token, now))
    {
        return http_error(
            StatusCode::UNAUTHORIZED,
            "Pairing link expired or already used. Generate a new pairing link.",
        );
    }
    // The limit counts the live device set — the stored configuration in
    // production, this run's devices in the preview — so a device paired
    // earlier in the run holds its place against later pairings.
    if gateway
        .live_access()
        .active_devices(now)
        .filter(|id| {
            gateway
                .revocation
                .sender(id)
                .is_none_or(|sender| !*sender.borrow())
        })
        .count()
        >= 20
    {
        return http_error(StatusCode::CONFLICT, "Remove an old paired device first");
    }
    let Ok(secret) = new_token() else {
        return http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not issue a device credential",
        );
    };
    let mut units = 0;
    let name = input
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("Phone")
        .chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            units += c.len_utf16();
            units <= 80
        })
        .collect();
    let device = Device {
        id: Uuid::new_v4().to_string(),
        name,
        expires_at: now.saturating_add(DEVICE_SECONDS * 1000),
        secret_hash: hash(&secret),
    };
    // The shared registry keeps one revocation signal per device, so a
    // later revocation reaches this pairing's connection and any new one.
    gateway.revocation.register(&device.id, false);
    match &gateway.production {
        // Production devices live in the deployed remote-access.json and
        // survive restarts and the next upgrade, exactly where the deployed
        // pair handler stores them.
        Some(control) => {
            if let Err(error) = control.store().pair_device(&device, &now_iso(), now) {
                return if error.kind() == std::io::ErrorKind::AlreadyExists {
                    http_error(
                        StatusCode::CONFLICT,
                        "A paired device with this identity already exists",
                    )
                } else {
                    http_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Could not save the paired device",
                    )
                };
            }
        }
        None => {
            if let Some(log) = &gateway.revocation_log
                && let Err(error) = log.store_device(&gateway.access.lock().unwrap(), &device, now)
            {
                return if error.kind() == std::io::ErrorKind::AlreadyExists {
                    http_error(
                        StatusCode::CONFLICT,
                        "A preview device with this identity already exists",
                    )
                } else {
                    http_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Could not save the preview device",
                    )
                };
            }
        }
    }
    // The paired device joins the listener's live device set immediately: it
    // authorizes and counts toward the limit for the rest of this run, the
    // way the persisted set holds it across restarts. A second pairing never
    // drops the first.
    gateway.access.lock().unwrap().add_device(device);
    let cookie_name = gateway.access.lock().unwrap().cookie_name();
    let secure = if cookie_name == "__Host-agenthq" {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{cookie_name}={secret}; Path=/; HttpOnly; SameSite=Strict; Max-Age={DEVICE_SECONDS}{secure}"
    );
    pairing.invitation = None;
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({"paired": true})),
    )
        .into_response()
}
