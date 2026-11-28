use crate::push::{same_registration, PushTarget, SubscriptionKeys};
use crate::{config, db::Connection, qrcode, utils::ping, vapid};
use eyre::Result;
use html::get_index;
use rocket::{
    get, post,
    response::{content::RawHtml, Responder},
    routes,
    serde::{json::Json, Deserialize, Serialize},
};
use std::{collections::HashMap, env};

use super::{metrics::MountMetrics, DB, METRICS, NEW_CO_TX};

mod html;

#[derive(Serialize)]
struct ApiResponse {
    mollysocket: HashMap<String, String>,
}

#[derive(Deserialize)]
struct ConnectionData {
    pub uuid: String,
    pub device_id: u32,
    pub password: String,
    pub endpoint: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub ping: Option<bool>,
}

/**
Order of the status:
1. If the connection is refused: [Refused]
2. If this is a new connection: [New]
3. If the credentials are updated: [CredsUpdated]
4. If the connection is known and forbidden: [Forbidden]
5. If the endpoint is updated: [EndpointUpdated]
6. Else: [Running]

If an error occured during the process: [InternalError]
*/
#[derive(Debug)]
enum RegistrationStatus {
    /// The connection is refused
    Refused(RefusedStatus),
    /// This is a new connection
    New,
    /// The registration credentials are updated,
    CredsUpdated(CredsUpdateStatus),
    /// The credentials are the same, and the connection in forbidden
    Forbidden,
    /// The endpoint is updated
    EndpointUpdated,
    /// The credentials and the endpoint are the same, and the connection in healthy
    Running,
    /// An error occurred
    InternalError,
    /// A legacy registration attempted to remove existing push encryption keys
    Downgrade,
}

// This is used to send the reponse to Molly
impl From<RegistrationStatus> for String {
    fn from(s: RegistrationStatus) -> Self {
        match s {
            RegistrationStatus::Refused(s) => s.into(),
            RegistrationStatus::New
            | RegistrationStatus::EndpointUpdated
            | RegistrationStatus::Running => "ok",
            RegistrationStatus::CredsUpdated(s) => s.into(),
            RegistrationStatus::Forbidden => "forbidden",
            RegistrationStatus::InternalError => "internal_error",
            RegistrationStatus::Downgrade => "internal_error",
        }
        .into()
    }
}

/**
Order of the status:
1. If UUID is forbidden [InvalidUuid]
2. If endpoint is forbidden [InvalidEndpoint]
*/
#[derive(Debug)]
enum RefusedStatus {
    /// The account id is forbidden
    InvalidUuid,
    /// The endpoint is forbidden
    InvalidEndpoint,
}

impl Into<&str> for RefusedStatus {
    fn into(self) -> &'static str {
        match &self {
            RefusedStatus::InvalidUuid => "invalid_uuid",
            RefusedStatus::InvalidEndpoint => "invalid_endpoint",
        }
    }
}

/**
Order of the status:
1. If the current connection is healthy [Ignore]
2. Else [Ok]
*/
#[derive(Debug)]
enum CredsUpdateStatus {
    /// The credentials are updated but the current connection is not forbidden
    Ignore,
    /// The credentials are updated
    Ok,
}

impl Into<&str> for CredsUpdateStatus {
    fn into(self) -> &'static str {
        match &self {
            CredsUpdateStatus::Ok => "ok",
            // If someone tries to register new creds for an healthy connection,
            // we return an internal_error.
            CredsUpdateStatus::Ignore => "internal_error",
        }
    }
}

struct Req<'r> {
    ua: &'r str,
    uri: Option<String>,
    airgapped: bool,
}

#[rocket::async_trait]
impl<'r> rocket::request::FromRequest<'r> for Req<'r> {
    type Error = ();

    async fn from_request(
        request: &'r rocket::request::Request<'_>,
    ) -> rocket::request::Outcome<Req<'r>, ()> {
        let ua = request.headers().get_one("user-agent").unwrap_or("");
        let airgapped = request.query_value::<&str>("airgapped").is_some();
        let origin = request
            .headers()
            .get_one("X-Original-URL")
            .map(|h| rocket::http::uri::Origin::parse(h).ok())
            .flatten()
            .unwrap_or_else(|| request.uri().clone());
        let path = origin.path().as_str();
        // We assume this is https
        let uri = request
            .host()
            .map(|h| format!("https://{}{}", h.to_string(), path));
        rocket::request::Outcome::Success(Req { ua, uri, airgapped })
    }
}

enum Resp {
    Json(Json<ApiResponse>),
    Html(RawHtml<String>),
}

impl<'r> Responder<'r, 'r> for Resp {
    fn respond_to(self, request: &'r rocket::Request<'_>) -> rocket::response::Result<'r> {
        match self {
            Resp::Json(r) => r.respond_to(request),
            Resp::Html(r) => r.respond_to(request),
        }
    }
}

#[get("/")]
fn index(req: Req) -> Resp {
    if req.ua.contains("Signal-Android") {
        Resp::Json(gen_api_rep(HashMap::new()))
    } else {
        Resp::Html(RawHtml(get_index(req.airgapped, req.uri.as_deref())))
    }
}

#[get("/discover")]
fn discover() -> Json<ApiResponse> {
    gen_api_rep(HashMap::new())
}

#[post("/", format = "application/json", data = "<co_data>")]
async fn register(co_data: Json<ConnectionData>) -> Json<ApiResponse> {
    let (mut status, previous) = registration_status(&co_data)
        .await
        .unwrap_or((RegistrationStatus::InternalError, None));
    // Any error will be turned into internal_error
    match status {
        RegistrationStatus::New => handle_new_connection(&co_data, None, true, false).await,
        RegistrationStatus::CredsUpdated(CredsUpdateStatus::Ok) => {
            handle_new_connection(&co_data, previous.as_ref(), true, true).await
        }
        RegistrationStatus::EndpointUpdated => {
            handle_new_connection(
                &co_data,
                previous.as_ref(),
                co_data.ping.unwrap_or(false),
                false,
            )
            .await
        }
        RegistrationStatus::Running => {
            async {
                // If the connection is "Running" then the device creds still exists,
                // if the user register on another server or delete the linked device,
                // then the connection ends with a 403 Forbidden
                // If the connection is for an invalid uuid or an error occured : we
                // have nothing to do, except if the request ask for a ping
                DB.update_last_registration(&co_data.uuid)?;
                let committed = DB.get(&co_data.uuid)?;
                if !same_registration(&connection_from_data(&co_data), &committed) {
                    Err(eyre::eyre!("registration changed before ping"))
                } else {
                    PushTarget::from_connection(&committed)?;
                    if co_data.ping.unwrap_or(false) {
                        ping_endpoint(&committed).await;
                    }
                    Ok(())
                }
            }
            .await
        }
        // Else, do nothing
        _ => Ok(()),
    }
    .unwrap_or_else(|_| status = RegistrationStatus::InternalError);

    log::debug!("Status: {status:?}");
    gen_api_rep(HashMap::from([(
        String::from("status"),
        String::from(status),
    )]))
}

/**
Add new a connection. Ping the endpoint if [ping],
decrease forbidden connections in metrics if
[dec_forbidden]
*/
async fn handle_new_connection(
    co_data: &ConnectionData,
    previous: Option<&Connection>,
    ping: bool,
    dec_forbidden: bool,
) -> Result<()> {
    let committed = new_connection(co_data, previous)?;
    log::debug!("Connection successfully added.");
    if ping {
        ping_endpoint(&committed).await;
    }
    if dec_forbidden {
        METRICS.forbiddens.dec();
    }
    Ok(())
}

fn new_connection(co_data: &ConnectionData, previous: Option<&Connection>) -> Result<Connection> {
    let co = connection_from_data(co_data);
    DB.replace_registration(&co, previous)?;
    let committed = DB.get(&co.uuid)?;
    if !same_registration(&co, &committed) {
        return Err(eyre::eyre!(
            "registration changed before it could be started"
        ));
    }
    PushTarget::from_connection(&committed)?;
    if let Some(tx) = &*NEW_CO_TX.lock().unwrap() {
        let _ = tx.unbounded_send(committed.clone());
    }
    Ok(committed)
}

fn connection_from_data(co_data: &ConnectionData) -> Connection {
    Connection::new(
        co_data.uuid.clone(),
        co_data.device_id,
        co_data.password.clone(),
        co_data.endpoint.clone(),
    )
    .with_keys(co_data.p256dh.clone(), co_data.auth.clone())
}

async fn ping_endpoint(connection: &Connection) {
    if let Err(error) = ping(connection).await {
        log::warn!("Could not ping committed registration: {error}");
    }
}

async fn registration_status(
    co_data: &ConnectionData,
) -> Result<(RegistrationStatus, Option<Connection>)> {
    co_data.subscription_keys()?;
    let endpoint_valid = config::is_endpoint_valid(&co_data.endpoint).await;
    let uuid_valid = config::is_uuid_valid(&co_data.uuid);

    if !uuid_valid {
        return Ok((
            RegistrationStatus::Refused(RefusedStatus::InvalidUuid),
            None,
        ));
    }

    if !endpoint_valid {
        return Ok((
            RegistrationStatus::Refused(RefusedStatus::InvalidEndpoint),
            None,
        ));
    }

    let Some(co) = DB.get_optional(&co_data.uuid)? else {
        return Ok((RegistrationStatus::New, None));
    };

    // A legacy registration or credential reset cannot silently revoke an
    // existing subscription. Key rotation remains allowed with matching creds.
    if registration_downgrades(&co, co_data) {
        return Ok((RegistrationStatus::Downgrade, None));
    }

    let status = if co.device_id == co_data.device_id && co.password == co_data.password {
        // Credentials are not updated
        if co.forbidden {
            RegistrationStatus::Forbidden
        } else if co.endpoint != co_data.endpoint
            || co.p256dh != co_data.p256dh
            || co.auth != co_data.auth
        {
            RegistrationStatus::EndpointUpdated
        } else {
            RegistrationStatus::Running
        }
    } else {
        // We return CredsUpdated only if the current connection is forbidden.
        // So it is impossible for someone to update a healthy connection
        // without the linked device password.
        if co.forbidden {
            RegistrationStatus::CredsUpdated(CredsUpdateStatus::Ok)
        } else {
            RegistrationStatus::CredsUpdated(CredsUpdateStatus::Ignore)
        }
    };
    Ok((status, Some(co)))
}

fn registration_downgrades(existing: &Connection, incoming: &ConnectionData) -> bool {
    (existing.p256dh.is_some() || existing.auth.is_some()) && incoming.p256dh.is_none()
}

impl ConnectionData {
    fn subscription_keys(&self) -> Result<Option<SubscriptionKeys>> {
        match (&self.p256dh, &self.auth) {
            (None, None) => Ok(None),
            (Some(p256dh), Some(auth)) => SubscriptionKeys::from_base64url(p256dh, auth)
                .map(Some)
                .map_err(|e| eyre::eyre!(e)),
            _ => Err(eyre::eyre!("p256dh and auth must be supplied together")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(p256dh: Option<&str>, auth: Option<&str>) -> ConnectionData {
        ConnectionData {
            uuid: "uuid".into(),
            device_id: 1,
            password: "password".into(),
            endpoint: "https://push.example/".into(),
            p256dh: p256dh.map(str::to_owned),
            auth: auth.map(str::to_owned),
            ping: None,
        }
    }

    #[test]
    fn registration_requires_a_valid_complete_pair_and_blocks_key_downgrade() {
        assert!(data(Some("bad"), None).subscription_keys().is_err());
        assert!(data(None, Some("bad")).subscription_keys().is_err());
        assert!(data(Some("bad"), Some("bad")).subscription_keys().is_err());
        assert!(data(None, None).subscription_keys().unwrap().is_none());

        let existing = Connection::new(
            "uuid".into(),
            1,
            "password".into(),
            "https://push.example/".into(),
        )
        .with_keys(Some("stored-public".into()), Some("stored-auth".into()));
        assert!(registration_downgrades(&existing, &data(None, None)));
        assert!(!registration_downgrades(
            &existing,
            &data(Some("rotated"), Some("rotated-auth"))
        ));
        let legacy = Connection::new(
            "uuid".into(),
            1,
            "password".into(),
            "https://push.example/".into(),
        );
        assert!(!registration_downgrades(&legacy, &data(None, None)));
    }
}

fn gen_api_rep(mut map: HashMap<String, String>) -> Json<ApiResponse> {
    map.insert(
        String::from("version"),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    Json(ApiResponse { mollysocket: map })
}

pub async fn launch() {
    if !config::should_start_webserver() {
        log::warn!("The web server is disabled, making mollysocket run in an air gapped mode. With this clients are less easy to set up and push might break.");
        log_qr_code();
        return;
    }

    let rocket_cfg = rocket::Config::figment()
        .merge(("address", config::get_host()))
        .merge(("port", config::get_port()));

    let _ = rocket::build()
        .configure(rocket_cfg)
        .mount("/", routes![index, discover, register])
        .mount_metrics("/metrics", &METRICS)
        .launch()
        .await;
}

fn log_qr_code() {
    match qrcode::gen_url_airgapped() {
        Ok(url) => {
            let qr_code = qrcode::url_to_printable_qr(&url);
            log::error!("Use the following QRcode: \n{}", qr_code);
        }
        Err(e) => {
            if let Some(vapid::Error::VapidKeyError) = e.downcast_ref::<vapid::Error>() {
                log::error!("VAPID key not found. Configure a VAPID key: https://github.com/mollyim/mollysocket?tab=readme-ov-file#vapid-key")
            }
        }
    }
}
