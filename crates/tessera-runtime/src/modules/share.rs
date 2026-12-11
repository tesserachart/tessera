use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tessera_cloud::{CloudError, NewShare, SharedLink, SharedSetup};
use tessera_host::{RuntimeModule, TsExports};
use tessera_protocol::tools::RiskTier;
use tessera_tools::{RateLimit, RegistryError, Tool, ToolCtx, ToolError, ToolMeta, ToolRegistry};
use ts_rs::TS;

use crate::modules::account::AccountService;

mod contract;
mod conversation;
mod desk;
mod import;
mod setup;
mod words;

pub use contract::*;
pub use desk::{DeskParts, ShareDesk};

const SHARE_ENTITLEMENT: &str = "share";

pub(crate) const MAX_TITLE: usize = 120;

const CREATE_RATE: RateLimit = RateLimit::new(0.2, 5);

const UNREACHABLE: &str = "Tessera Cloud can’t be reached. Try again in a moment.";

const KEPT_ALL_LINKS: &str = "You have as many shared links as an account keeps. Delete one in Settings › App › Shares, then share again.";

/// A link the user shared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    /// Its id, the last part of the link.
    pub id: String,
    /// The unlisted link anyone holding it can open, signed out.
    pub url: String,
    /// What was shared: `indicator`, `template`, `layout`, `conversation`, or `chart` for a chart picture that no longer opens.
    pub kind: String,
    /// What the page calls it (`RSI`).
    pub title: String,
    /// When it was shared (RFC 3339).
    pub created_at: String,
}

impl From<SharedLink> for ShareLink {
    fn from(l: SharedLink) -> Self {
        Self {
            id: l.id,
            url: l.url,
            kind: l.kind,
            title: l.title,
            created_at: l.created_at,
        }
    }
}

/// `share.list` input. It takes no parameters; `{}` is the only valid value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShareListInput {}

/// `share.list` output: the user's own links.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShareListOutput {
    /// Whether this account can share now: signed in to Tessera with sharing on.
    pub available: bool,
    /// The links, newest first; empty when sharing is not available.
    pub shares: Vec<ShareLink>,
}

/// `share.delete` input: the link to take down.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShareDeleteInput {
    /// The link's id (from share.list).
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShareDeleteOutput {
    /// The id taken down; its link no longer opens.
    pub id: String,
}

#[async_trait]
pub trait ShareCloud: Send + Sync + 'static {
    fn available(&self) -> bool;

    async fn create(&self, share: &NewShare) -> Result<SharedLink, CloudError>;

    async fn list(&self) -> Result<Vec<SharedLink>, CloudError>;

    async fn delete(&self, id: &str) -> Result<(), CloudError>;

    fn base(&self) -> Option<String>;

    async fn setup(&self, id: &str) -> Result<SharedSetup, CloudError>;
}

pub struct CloudShares(pub Arc<AccountService>);

#[async_trait]
impl ShareCloud for CloudShares {
    fn available(&self) -> bool {
        self.0.signed_in()
            && self
                .0
                .state()
                .entitlements
                .iter()
                .any(|e| e == SHARE_ENTITLEMENT)
    }

    async fn create(&self, share: &NewShare) -> Result<SharedLink, CloudError> {
        self.0.cloud()?.create_share(share).await
    }

    async fn list(&self) -> Result<Vec<SharedLink>, CloudError> {
        self.0.cloud()?.shares().await
    }

    async fn delete(&self, id: &str) -> Result<(), CloudError> {
        self.0.cloud()?.delete_share(id).await
    }

    fn base(&self) -> Option<String> {
        self.0.public_cloud().map(|c| c.base().to_owned())
    }

    async fn setup(&self, id: &str) -> Result<SharedSetup, CloudError> {
        match self.0.public_cloud() {
            Some(c) => c.shared_setup(id).await,
            None => Err(CloudError::SignedOut),
        }
    }
}

pub(crate) fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if units(s) <= max {
        return s.to_owned();
    }
    let room = max.saturating_sub(1);
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        used += c.len_utf16();
        if used > room {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

fn cloud_error(e: CloudError) -> ToolError {
    if e.needs_sign_in() {
        ToolError::permission_denied("Sign in to Tessera to share.")
    } else if e.is_unreachable() {
        ToolError::unavailable(UNREACHABLE)
    } else if let CloudError::Server { status: 404, .. } = e {
        ToolError::not_found("That link is already gone.")
    } else if let CloudError::Server {
        status: 503 | 403, ..
    } = e
    {
        ToolError::unavailable("Sharing isn’t on for this account.")
    } else if matches!(&e, CloudError::Server { status: 429, code: Some(c) } if c == "share_limit")
    {
        ToolError::rejected(KEPT_ALL_LINKS)
    } else {
        tracing::warn!(error = %e, "Tessera Cloud refused a share");
        ToolError::unavailable("Tessera Cloud couldn’t take the share. Try again in a moment.")
    }
}

fn link_error(e: CloudError) -> ToolError {
    match e {
        CloudError::Unreachable(_) | CloudError::Server { status: 500.., .. } => {
            ToolError::unavailable(UNREACHABLE)
        }
        CloudError::Invalid(why) => desk::not_a_share(why),
        other => {
            tracing::info!(error = %other, "a shared link did not open");
            ToolError::not_found(desk::LINK_GONE)
        }
    }
}

pub struct ShareService {
    cloud: Arc<dyn ShareCloud>,
}

impl std::fmt::Debug for ShareService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareService").finish_non_exhaustive()
    }
}

impl ShareService {
    pub fn new(cloud: Arc<dyn ShareCloud>) -> Arc<Self> {
        Arc::new(Self { cloud })
    }

    pub(crate) fn ready(&self) -> Result<(), ToolError> {
        if self.cloud.available() {
            Ok(())
        } else {
            Err(ToolError::unavailable("Sign in to Tessera to share."))
        }
    }

    pub(crate) fn base(&self) -> Option<String> {
        self.cloud.base()
    }

    pub(crate) async fn create(&self, share: &NewShare) -> Result<ShareLink, ToolError> {
        self.ready()?;
        Ok(self.cloud.create(share).await.map_err(cloud_error)?.into())
    }

    pub(crate) async fn fetch(&self, id: &str) -> Result<SharedSetup, ToolError> {
        self.cloud.setup(id).await.map_err(link_error)
    }

    pub async fn list(&self) -> Result<ShareListOutput, ToolError> {
        if !self.cloud.available() {
            return Ok(ShareListOutput {
                available: false,
                shares: Vec::new(),
            });
        }
        let shares = self.cloud.list().await.map_err(cloud_error)?;
        Ok(ShareListOutput {
            available: true,
            shares: shares.into_iter().map(ShareLink::from).collect(),
        })
    }

    pub async fn delete(&self, input: &ShareDeleteInput) -> Result<ShareDeleteOutput, ToolError> {
        self.ready()?;
        let id = input.id.trim();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(ToolError::invalid_input("that is not a share id"));
        }
        self.cloud.delete(id).await.map_err(cloud_error)?;
        tracing::info!(share = %id, "share deleted");
        Ok(ShareDeleteOutput { id: id.to_owned() })
    }
}

pub struct ShareModule {
    pub shares: Arc<ShareService>,
    pub desk: Arc<ShareDesk>,
}

impl std::fmt::Debug for ShareModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareModule").finish_non_exhaustive()
    }
}

impl RuntimeModule for ShareModule {
    fn name(&self) -> &'static str {
        "share"
    }

    fn register_tools(&self, r: &mut ToolRegistry) -> Result<(), RegistryError> {
        r.register(ListTool(Arc::clone(&self.shares)))?;
        r.register(DeleteTool(Arc::clone(&self.shares)))?;
        r.register(PreviewConversationTool(Arc::clone(&self.desk)))?;
        r.register(ConversationTool(Arc::clone(&self.desk)))?;
        r.register(SetupTool(Arc::clone(&self.desk)))?;
        r.register(OpenTool(Arc::clone(&self.desk)))?;
        r.register(AddTool(Arc::clone(&self.desk)))?;
        Ok(())
    }
}

pub fn ts_exports() -> TsExports {
    TsExports::new("tessera-runtime (share)")
        .tool::<ShareListInput, ShareListOutput>("share.list")
        .tool::<ShareDeleteInput, ShareDeleteOutput>("share.delete")
        .tool::<ShareConversationInput, SharedConversation>("share.preview_conversation")
        .tool::<ShareConversationInput, ShareLink>("share.conversation")
        .tool::<ShareSetupInput, ShareLink>("share.setup")
        .tool::<ShareOpenInput, SharedItem>("share.open")
        .tool::<ShareAddInput, ShareAddOutput>("share.add")
}

struct ListTool(Arc<ShareService>);

#[async_trait]
impl Tool for ListTool {
    type Input = ShareListInput;
    type Output = ShareListOutput;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.list", "Read your shared links", RiskTier::Read)
            .description("The links the signed-in user shared, newest first, and whether sharing is available to them now.")
            .user_only()
            .quiet()
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _input: ShareListInput,
    ) -> Result<ShareListOutput, ToolError> {
        self.0.list().await
    }
}

struct DeleteTool(Arc<ShareService>);

#[async_trait]
impl Tool for DeleteTool {
    type Input = ShareDeleteInput;
    type Output = ShareDeleteOutput;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.delete", "Delete a shared link", RiskTier::Modify)
            .description(
                "Takes down one of the user's shared links: its page stops opening for anyone.",
            )
            .user_only()
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        input: ShareDeleteInput,
    ) -> Result<ShareDeleteOutput, ToolError> {
        self.0.delete(&input).await
    }
}

struct PreviewConversationTool(Arc<ShareDesk>);

#[async_trait]
impl Tool for PreviewConversationTool {
    type Input = ShareConversationInput;
    type Output = SharedConversation;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new(
            "share.preview_conversation",
            "Preview a shared conversation",
            RiskTier::Read,
        )
        .description("The public page an analyst conversation would make, exactly as share.conversation would upload it: what was said and the steps the analyst took (never what a tool was given or returned), with every account's id and name, links, hosts and secrets taken out, position sizes hidden, and money amounts hidden unless showPnl. Nothing leaves this machine.")
        .user_only()
        .quiet()
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        input: ShareConversationInput,
    ) -> Result<SharedConversation, ToolError> {
        self.0.preview(&input).await
    }
}

struct ConversationTool(Arc<ShareDesk>);

#[async_trait]
impl Tool for ConversationTool {
    type Input = ShareConversationInput;
    type Output = ShareLink;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.conversation", "Share a conversation", RiskTier::Modify)
            .description("Uploads an analyst conversation to Tessera Cloud as share.preview_conversation shows it and answers an unlisted link that opens signed out. Only the signed-in owner can list or delete it (share.list, share.delete).")
            .user_only()
            .rate_limit(CREATE_RATE)
            .timeout_ms(100_000)
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        input: ShareConversationInput,
    ) -> Result<ShareLink, ToolError> {
        self.0.conversation(&input).await
    }
}

struct SetupTool(Arc<ShareDesk>);

#[async_trait]
impl Tool for SetupTool {
    type Input = ShareSetupInput;
    type Output = ShareLink;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.setup", "Share an indicator, template or workspace", RiskTier::Modify)
            .description("Uploads an indicator (with its chart's settings for it, and its code when it is a custom one), a chart template or a workspace to Tessera Cloud by its settings only: no prices, bars, drawings, notes, orders, trade tickets or account. Answers an unlisted link that opens signed out and that another Tessera adds with share.add.")
            .user_only()
            .rate_limit(CREATE_RATE)
            .timeout_ms(100_000)
    }

    async fn call(&self, _ctx: &ToolCtx, input: ShareSetupInput) -> Result<ShareLink, ToolError> {
        self.0.setup(&input).await
    }
}

struct OpenTool(Arc<ShareDesk>);

#[async_trait]
impl Tool for OpenTool {
    type Input = ShareOpenInput;
    type Output = SharedItem;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.open", "Open a shared link", RiskTier::Read)
            .description("Reads what a shared indicator, template or workspace link holds before anything is added: its name, what it is, its settings and the code it brings. Takes only this Tessera's own share links; works signed out.")
            .user_only()
    }

    async fn call(&self, _ctx: &ToolCtx, input: ShareOpenInput) -> Result<SharedItem, ToolError> {
        self.0.open(&input).await
    }
}

struct AddTool(Arc<ShareDesk>);

#[async_trait]
impl Tool for AddTool {
    type Input = ShareAddInput;
    type Output = ShareAddOutput;

    fn meta(&self) -> ToolMeta {
        ToolMeta::new("share.add", "Add from a shared link", RiskTier::Modify)
            .description("Adds what a shared link holds to this Tessera: an indicator onto a chart (the active one when none is named) as the user's own, a template saved under a name of its own and applied when a chart is named, or a workspace saved as a new one. A custom indicator it brings joins the Indicators area, or the one already there with the same name and code is used. Works signed out.")
            .user_only()
            .timeout_ms(60_000)
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        input: ShareAddInput,
    ) -> Result<ShareAddOutput, ToolError> {
        self.0.add(&input).await
    }
}

#[cfg(test)]
mod tests;
