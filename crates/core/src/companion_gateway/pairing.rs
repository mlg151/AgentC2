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
    // The deployed invitation directory. The pair endpoint reads the current
    // invitation file on demand and consumes it only on a valid token, so a
    // pending link survives invalid attempts, replacement reads, and restarts
    // until valid consumption, expiry, or explicit invalidation.
    directory: PathBuf,
    attempts: u8,
    reset_at: Instant,
}

impl Pairing {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self {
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

    /// The currently claimable invitation: read from the directory on demand
    /// without removing it, the way the deployed pair endpoint reads the
    /// pending link. Only a valid token retires the file.
    fn current_invitation(
        &self,
        access: &crate::companion_access::AccessState,
    ) -> Option<Invitation> {
        access.read_invitation(&self.directory).ok()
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
    let mut lifecycle = gateway
        .production
        .as_ref()
        .map(|control| (control, control.lifecycle()));
    if let Some((control, state)) = lifecycle.as_mut()
        && control.check_current(state).is_err()
    {
        return http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Remote access settings changed on disk",
        );
    }
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    let pairing = gateway.pairing.as_ref().unwrap().lock().unwrap();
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
    // The claim must be durable before any credential can be published. A
    // concurrent replacement must not let the old token consume a new link.
    let Ok((claimed, pending)) = gateway
        .access
        .lock()
        .unwrap()
        .claim_recoverable(&pairing.directory)
    else {
        return http_error(
            StatusCode::UNAUTHORIZED,
            "Pairing link expired or already used. Generate a new pairing link.",
        );
    };
    if !claimed.matches(&input.token, now_ms()) {
        return http_error(
            StatusCode::UNAUTHORIZED,
            "Pairing link expired or already used. Generate a new pairing link.",
        );
    }
    match &gateway.production {
        // Production devices live in the deployed remote-access.json and
        // survive restarts and the next upgrade, exactly where the deployed
        // pair handler stores them.
        Some(control) => {
            if let Err(error) = control.store().pair_device(&device, &now_iso(), now) {
                // A post-rename durability failure or external change latches
                // the store closed. Never restore a possibly consumed claim.
                if let Some((control, state)) = lifecycle.as_mut()
                    && control.check_current(state).is_ok()
                    && pending.restore(&pairing.directory).is_err()
                {
                    return http_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Could not restore the previous pairing link; generate a new one",
                    );
                }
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
    gateway.revocation.register(&device.id, false);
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
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({"paired": true})),
    )
        .into_response()
}
