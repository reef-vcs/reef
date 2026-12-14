//! `reef.api.v1.PushService` (R3.40, ADR 0119): a paired device's Web Push
//! subscription. `GetPushStatus` is a READ open to any token but answers
//! `available = false` to a caller that is not a device, so the VAPID key
//! never reaches a socket or web call. The two writes are a device's alone.

use std::sync::Arc;

use reef_api::v1::push_service_server::PushService;
use reef_api::v1::{
    GetPushStatusRequest, GetPushStatusResponse, PushDelivery, PushSubscription,
    SubscribePushRequest, SubscribePushResponse, UnsubscribePushRequest, UnsubscribePushResponse,
};
use tonic::{Request, Response, Status};

use super::convert::timestamp;
use super::{remote_of, web_of};
use crate::daemon::AppState;
use crate::db::push::PushRow;
use crate::error::status;
use crate::push::PushError;

/// Serves `PushService`.
#[derive(Debug)]
pub struct PushHandler {
    state: Arc<AppState>,
}

impl PushHandler {
    /// A service over `state`'s subscriptions.
    pub fn new(state: Arc<AppState>) -> PushHandler {
        PushHandler { state }
    }

    /// The calling device's token, or the refusal of a call that is not a
    /// paired device's.
    fn device<'a, T>(
        request: &'a Request<T>,
        method: &'static str,
        path: &str,
    ) -> Result<&'a crate::remote::Caller, Status> {
        crate::web::rules::check_device_only(web_of(request).is_some(), path).map_err(status)?;
        remote_of(request)
            .filter(|caller| caller.device.is_some())
            .ok_or_else(|| status(PushError::DeviceRequired { method }))
    }
}

fn delivery(row: &PushRow) -> Option<PushDelivery> {
    let sent_at = row.last_sent_at?;
    Some(PushDelivery {
        sent_at: Some(timestamp(sent_at)),
        status: i32::from(row.last_status.unwrap_or(0)),
        error: row.last_error.clone().unwrap_or_default(),
        failing_since: row.failing_since.map(timestamp),
    })
}

fn subscription(row: &PushRow) -> PushSubscription {
    PushSubscription {
        id: row.id.clone(),
        created_at: Some(timestamp(row.created_at)),
        last: delivery(row),
    }
}

#[tonic::async_trait]
impl PushService for PushHandler {
    async fn get_push_status(
        &self,
        request: Request<GetPushStatusRequest>,
    ) -> Result<Response<GetPushStatusResponse>, Status> {
        let Some(caller) = remote_of(&request).filter(|caller| caller.device.is_some()) else {
            return Ok(Response::new(GetPushStatusResponse::default()));
        };
        let status = self
            .state
            .push
            .status(&self.state, &caller.token_id)
            .map_err(status)?;
        Ok(Response::new(status))
    }

    async fn subscribe_push(
        &self,
        request: Request<SubscribePushRequest>,
    ) -> Result<Response<SubscribePushResponse>, Status> {
        let path = "/reef.api.v1.PushService/SubscribePush";
        let caller = Self::device(&request, "SubscribePush", path)?
            .token_id
            .clone();
        if !crate::push::Push::available(&self.state) {
            return Err(status(PushError::Off));
        }
        let request = request.into_inner();
        if request.p256dh.len() != 65 || request.p256dh.first() != Some(&0x04) {
            return Err(status(PushError::InvalidKeys { field: "p256dh" }));
        }
        if request.auth.len() != 16 {
            return Err(status(PushError::InvalidKeys { field: "auth" }));
        }
        // The size is the shape, not the curve: a blob that is no P-256 point
        // would be stored and then fail every send until the seven-day
        // deletion, so the agreement is made once here instead.
        crate::push::crypto::agree(&crate::push::crypto::Keys {
            p256dh: &request.p256dh,
            auth: &request.auth,
        })
        .map_err(status)?;
        let key = self.state.push.vapid(&self.state).map_err(status)?;
        self.state
            .push
            .check_endpoint(&request.endpoint)
            .await
            .map_err(status)?;
        let row = self
            .state
            .db
            .upsert_push_subscription(&crate::db::push::NewPushRow {
                token_id: caller,
                endpoint: request.endpoint,
                p256dh: request.p256dh,
                auth: request.auth,
                vapid_key: key.fingerprint().to_owned(),
            })
            .map_err(status)?;
        let (welcome, message) = self
            .state
            .push
            .welcome(&self.state, &row)
            .await
            .map_err(status)?;
        match self.state.db.has_push_subscription(&row.token_id) {
            Ok(true) => self.state.push.ensure_running(&self.state),
            Ok(false) => {}
            Err(error) => return Err(status(error)),
        }
        let stored = self
            .state
            .db
            .push_subscription(&row.token_id)
            .map_err(status)?;
        Ok(Response::new(SubscribePushResponse {
            subscription: stored.as_ref().map(subscription),
            welcome: Some(PushDelivery {
                sent_at: Some(timestamp(welcome.sent_at)),
                status: i32::from(welcome.status),
                error: welcome.error.unwrap_or_default(),
                failing_since: welcome.failing_since.map(timestamp),
            }),
            message,
        }))
    }

    async fn unsubscribe_push(
        &self,
        request: Request<UnsubscribePushRequest>,
    ) -> Result<Response<UnsubscribePushResponse>, Status> {
        let path = "/reef.api.v1.PushService/UnsubscribePush";
        let caller = Self::device(&request, "UnsubscribePush", path)?
            .token_id
            .clone();
        let removed = self
            .state
            .db
            .delete_push_subscription(&caller)
            .map_err(status)?;
        self.state.push.wake();
        Ok(Response::new(UnsubscribePushResponse { removed }))
    }
}
