//! 设备凭据只发给最初的实例。终端仅显示同源验证页和供人工输入的短码。
use super::{Api, Error, Result, StatusCode, Token};
use crate::browser::CLIENT;
use serde::Deserialize;
use tokio::time::{Duration, sleep, timeout};

#[derive(Deserialize)]
struct Device {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u32,
    interval: u32,
}

#[derive(Deserialize)]
struct PollError {
    error: String,
}

impl Api {
    pub(super) async fn device_token(&self, wait: u32) -> Result<Token> {
        let device: Device = Self::json(
            self.client
                .post(self.endpoint("/api/v1/cli/device/code"))
                .form(&[("client_id", CLIENT)]),
        )
        .await?;
        let mut expected = self.endpoint("/cli/authorize");
        expected.set_query(Some("device"));
        if device.verification_uri != expected.as_str()
            || device.interval == 0
            || device.device_code.is_empty()
            || device.user_code.len() != 11
            || !device.user_code.bytes().enumerate().all(|(i, b)| {
                if i == 5 {
                    b == b'-'
                } else {
                    b.is_ascii_uppercase() || b.is_ascii_digit()
                }
            })
        {
            return Err(Error::Failed("Invalid device authorization response."));
        }
        eprintln!(
            "1. Open this URL on another device:\n{expected}\n2. Enter this one-time code and approve Stravia CLI:\nCode: {}",
            device.user_code
        );
        let limit = Duration::from_secs(wait.min(device.expires_in).into());
        eprintln!("Waiting for approval (Ctrl-C to cancel)...");
        timeout(limit, self.poll_device(&device))
            .await
            .map_err(|_| {
                Error::Failed("Device authorization timed out. Run `stravia login --device` again.")
            })?
    }

    async fn poll_device(&self, device: &Device) -> Result<Token> {
        let mut interval = Duration::from_secs(device.interval.into());
        loop {
            sleep(interval).await;
            let response = Self::request(
                self.client
                    .post(self.endpoint("/api/v1/cli/device/token"))
                    .form(&[
                        ("client_id", CLIENT),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", device.device_code.as_str()),
                    ]),
            )
            .await?;
            if response.status() != StatusCode::BAD_REQUEST {
                return Self::decode(Self::checked(response)?).await;
            }
            let failure: PollError = Self::decode(response).await?;
            match failure.error.as_str() {
                "authorization_pending" => (),
                "slow_down" => interval += Duration::from_secs(5),
                "access_denied" => return Err(Error::Denied),
                "expired_token" => return Err(Error::Failed("Device authorization expired.")),
                _ => return Err(Error::Failed("Device authorization failed.")),
            }
        }
    }
}
