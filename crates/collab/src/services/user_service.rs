use anyhow::{Context as _, anyhow};
use async_trait::async_trait;
use cloud_api_types::internal_api::{
    self, LookUpUsersByLegacyIdBody, LookUpUsersByLegacyIdResponse,
};
use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;

use crate::Result;
use crate::db::UserId;
use crate::entities::User;

#[async_trait]
pub trait UserService: Send + Sync + 'static {
    async fn get_users_by_ids(&self, ids: Vec<UserId>) -> Result<Vec<User>>;
}

/// A [`UserService`] implementation backed by Cloud.
pub struct CloudUserService {
    http_client: reqwest::Client,
    zed_cloud_url: String,
    internal_api_key: String,
}

impl CloudUserService {
    pub fn new(
        http_client: reqwest::Client,
        zed_cloud_url: String,
        internal_api_key: String,
    ) -> Self {
        Self {
            http_client,
            zed_cloud_url,
            internal_api_key,
        }
    }

    async fn send_request<T: DeserializeOwned + 'static>(
        &self,
        request: RequestBuilder,
    ) -> Result<T> {
        let request = request
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.internal_api_key))
            .build()
            .context("failed to build request")?;

        let response = self
            .http_client
            .execute(request)
            .await
            .context("failed to send request to Cloud")?;

        let status = response.status();
        match response.error_for_status() {
            Ok(response) => {
                let response_body: T = response
                    .json()
                    .await
                    .context("failed to parse response body")?;

                Ok(response_body)
            }
            Err(_err) => Err(anyhow!("request to Cloud failed with status {status}",))?,
        }
    }
}

#[async_trait]
impl UserService for CloudUserService {
    async fn get_users_by_ids(&self, ids: Vec<UserId>) -> Result<Vec<User>> {
        let response_body: LookUpUsersByLegacyIdResponse = self
            .send_request(
                self.http_client
                    .post(format!(
                        "{}/internal/users/look_up_by_legacy_id",
                        self.zed_cloud_url
                    ))
                    .json(&LookUpUsersByLegacyIdBody {
                        legacy_user_ids: ids.into_iter().map(|id| id.0).collect(),
                    }),
            )
            .await?;

        Ok(response_body.users.into_iter().map(User::from).collect())
    }
}

impl From<internal_api::User> for User {
    fn from(user: internal_api::User) -> Self {
        Self {
            id: UserId(user.legacy_user_id),
            username: user.username,
            avatar_url: user.avatar_url,
            github_login: user.github_login,
            name: user.name,
            admin: user.admin,
            connected_once: user.connected_once,
        }
    }
}
