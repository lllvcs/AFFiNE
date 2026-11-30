mod context;
mod dispatch;
mod options;
mod stream;

use std::{
  collections::HashMap,
  sync::{Arc, RwLock},
  time::Duration,
};

use gcp_auth::TokenProvider;
use llm_adapter::capability::declared_model_matches;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

use super::{BackendRuntime, RuntimeError, RuntimeResult, to_napi_error};
use crate::{
  llm::{
    CopilotExecuteInput, CopilotRouteCheckInput,
    route::{self, AuthorizedProviderProfile, AuthorizedRouteTargets, ResolvedManagedTarget},
  },
  runtime::{BackendRuntimeConfig, Deployment},
};

/// Cap on how many profiles/models a route failure diagnostic spells out, so a
/// large workspace cannot turn one error message into a wall of text.
const ROUTE_DIAGNOSTIC_LIMIT: usize = 8;

pub(super) type ManagedTokenProviderCache = RwLock<HashMap<String, Arc<OnceCell<Arc<dyn TokenProvider>>>>>;
pub(super) const COPILOT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30 * 60);

struct AuthorizedCopilotRoute {
  config: std::sync::Arc<BackendRuntimeConfig>,
  slot: route::CatalogSlot,
  profiles: Vec<route::AuthorizedProviderProfile>,
  targets: AuthorizedRouteTargets,
}

pub(super) struct EmbeddingTarget {
  pub(super) fingerprint: String,
  pub(super) route_source: &'static str,
  pub(super) provider: String,
  pub(super) model_id: String,
  pub(super) endpoint_fingerprint: String,
}

#[derive(Clone)]
pub(super) struct BackgroundEmbeddingProvider {
  pool: sqlx::PgPool,
  config: Arc<RwLock<Arc<BackendRuntimeConfig>>>,
  managed_token_providers: Arc<ManagedTokenProviderCache>,
}

impl BackgroundEmbeddingProvider {
  pub(super) fn new(
    pool: sqlx::PgPool,
    config: Arc<RwLock<Arc<BackendRuntimeConfig>>>,
    managed_token_providers: Arc<ManagedTokenProviderCache>,
  ) -> Self {
    Self {
      pool,
      config,
      managed_token_providers,
    }
  }

  fn config(&self) -> RuntimeResult<Arc<BackendRuntimeConfig>> {
    self
      .config
      .read()
      .map(|config| Arc::clone(&config))
      .map_err(|_| RuntimeError::invalid_state("BackendRuntime config lock poisoned"))
  }

  async fn route(&self, workspace_id: &str) -> RuntimeResult<AuthorizedCopilotRoute> {
    let config = self.config()?;
    if !config.copilot.enabled {
      return Err(RuntimeError::invalid_state("copilot_disabled"));
    }
    let slot = route::slot("index.embedding").expect("embedding route slot must exist");
    let access = crate::llm::CopilotAccessProjection {
      route_allowed: true,
      managed_tier: route::CopilotManagedTier::Standard,
      server_byok: true,
      local_byok: false,
    };
    let profiles = context::load_profiles(
      &self.pool,
      &config,
      context::ProfileLoadInput {
        workspace_id: Some(workspace_id),
        user_id: None,
        local_lease_id: None,
        access: &access,
      },
    )
    .await?;
    let managed_target = context::load_managed_target(&config.copilot, &slot, None, access.managed_tier, None)?;
    let targets = match route::decide(route::RoutePolicyInput {
      slot: &slot,
      deployment: config.deployment,
      byok_enabled: config.copilot.byok.enabled,
      access_available: true,
      profiles: &profiles,
      managed_target: managed_target.as_ref(),
      target_override: None,
      target_override_managed: false,
    }) {
      route::RouteDecision::Ready(AuthorizedRouteTargets::Byok(mut candidates)) => {
        candidates.truncate(1);
        AuthorizedRouteTargets::Byok(candidates)
      }
      route::RouteDecision::Ready(targets) => targets,
      route::RouteDecision::Denied(reason) => return Err(RuntimeError::invalid_input(reason_name(reason))),
      route::RouteDecision::NoRoute(reason) => return Err(RuntimeError::invalid_state(reason_name(reason))),
    };
    Ok(AuthorizedCopilotRoute {
      config,
      slot,
      profiles,
      targets,
    })
  }

  pub(super) async fn target(&self, workspace_id: &str) -> RuntimeResult<EmbeddingTarget> {
    target_from_route(&self.route(workspace_id).await?)
  }

  pub(super) async fn embed(
    &self,
    workspace_id: &str,
    expected_fingerprint: &str,
    inputs: Vec<String>,
    task_type: &str,
  ) -> RuntimeResult<Vec<Vec<f32>>> {
    let authorized = self.route(workspace_id).await?;
    let target = target_from_route(&authorized)?;
    if target.fingerprint != expected_fingerprint {
      return Err(RuntimeError::invalid_state("embedding_space_changed"));
    }
    let managed_credential = resolve_managed_credential(&authorized.targets, &self.managed_token_providers).await?;
    let request = llm_adapter::router::ExecutableRequest::Embedding(llm_adapter::core::EmbeddingRequest {
      model: target.model_id,
      inputs,
      dimensions: Some(1024),
      task_type: Some(task_type.to_string()),
    });
    let config = authorized.config;
    let slot = authorized.slot;
    let profiles = authorized.profiles;
    let targets = authorized.targets;
    tokio::task::spawn_blocking(move || {
      dispatch::execute_embeddings(config, slot, request, profiles, targets, managed_credential)
    })
    .await
    .map_err(|error| RuntimeError::invalid_state(format!("embedding execution task failed: {error}")))?
  }
}

fn target_from_route(authorized: &AuthorizedCopilotRoute) -> RuntimeResult<EmbeddingTarget> {
  let (route_source, provider, model_id, endpoint_identity) = match &authorized.targets {
    AuthorizedRouteTargets::Managed(target) => (
      "managed",
      target.provider.as_str().to_string(),
      target.target.wire_model().to_string(),
      if target.provider.uses_default_endpoint(&target.credential_config) {
        "ProviderDefault".to_string()
      } else {
        format!("Custom({:?})", target.target.endpoint())
      },
    ),
    AuthorizedRouteTargets::Byok(candidates) => {
      let candidate = candidates
        .first()
        .ok_or_else(|| RuntimeError::invalid_state("embedding_route_unavailable"))?;
      let profile = authorized
        .profiles
        .get(candidate.profile_index)
        .ok_or_else(|| RuntimeError::invalid_state("invalid embedding route profile"))?;
      if profile.source == route::ProfileSource::Local {
        return Err(RuntimeError::invalid_state("embedding_route_unavailable"));
      }
      let model = profile
        .models
        .get(candidate.model_index)
        .ok_or_else(|| RuntimeError::invalid_state("invalid embedding route model"))?;
      (
        "byok",
        profile.provider.clone(),
        model.model_id.clone(),
        match &profile.endpoint {
          crate::llm::byok::ByokEndpoint::ProviderDefault => "ProviderDefault".to_string(),
          crate::llm::byok::ByokEndpoint::OpenAiCompatible { url, .. }
          | crate::llm::byok::ByokEndpoint::AnthropicCompatible { url } => format!("Custom({url:?})"),
        },
      )
    }
  };
  let endpoint_fingerprint = hex::encode(Sha256::digest(endpoint_identity.as_bytes()));
  let identity = format!("{route_source}|{provider}|{endpoint_fingerprint}|{model_id}|1024|cosine|1");
  Ok(EmbeddingTarget {
    fingerprint: hex::encode(Sha256::digest(identity.as_bytes())),
    route_source,
    provider,
    model_id,
    endpoint_fingerprint,
  })
}

#[napi_derive::napi]
impl BackendRuntime {
  pub(super) async fn resolve_background_embedding_target(&self, workspace_id: &str) -> RuntimeResult<EmbeddingTarget> {
    BackgroundEmbeddingProvider::new(
      self.pool().await?,
      Arc::clone(&self.config),
      Arc::clone(&self.managed_token_providers),
    )
    .target(workspace_id)
    .await
  }

  #[napi]
  pub async fn execute_copilot(&self, input: CopilotExecuteInput) -> napi::Result<String> {
    self.execute_copilot_inner(input).await.map_err(to_napi_error)
  }

  #[napi]
  pub async fn assert_copilot_route(&self, input: CopilotRouteCheckInput) -> napi::Result<()> {
    let slot = route::slot(&input.slot).ok_or_else(|| RuntimeError::invalid_input("unknown copilot route slot"));
    self
      .authorize_copilot_route(input, slot.map_err(to_napi_error)?)
      .await
      .map(|_| ())
      .map_err(to_napi_error)
  }
}

impl BackendRuntime {
  async fn execute_copilot_inner(&self, input: CopilotExecuteInput) -> RuntimeResult<String> {
    let (config, slot, request, profiles, targets, managed_credential) = self.prepare_copilot(input).await?;
    let output = tokio::task::spawn_blocking(move || {
      dispatch::execute(config, slot, request, profiles, targets, managed_credential)
    })
    .await
    .map_err(|error| RuntimeError::invalid_state(format!("copilot execution task failed: {error}")))??;
    serde_json::to_string(&output).map_err(|error| RuntimeError::json("serialize copilot execution failed", error))
  }

  pub(super) async fn prepare_copilot(
    &self,
    input: CopilotExecuteInput,
  ) -> RuntimeResult<stream::PreparedCopilotExecution> {
    let CopilotExecuteInput {
      slot,
      built_in_route_id,
      workspace_id,
      user_id,
      local_lease_id,
      access,
      managed_target_id,
      target_override,
      request,
    } = input;
    let base_slot = route::slot(&slot).ok_or_else(|| RuntimeError::invalid_input("unknown copilot route slot"))?;
    let (requested_slot, mut request) = dispatch::request_and_slot(base_slot.clone(), request)?;
    let route_input = CopilotRouteCheckInput {
      slot: requested_slot.id.to_string(),
      built_in_route_id,
      workspace_id,
      user_id,
      local_lease_id,
      access,
      managed_target_id,
      target_override,
    };
    let authorized = match self
      .authorize_copilot_route(route_input.clone(), requested_slot.clone())
      .await
    {
      Ok(authorized) => authorized,
      Err(error) => {
        // A model that cannot call tools is still a perfectly usable chat model:
        // the tool definitions are how the assistant reaches the workspace, not
        // what it needs in order to answer. Retry once without them, or every
        // self-hosted BYOK deployment whose only model is a plain completion
        // endpoint loses the whole AI panel - which is exactly what
        // `no_compatible_target` reported before this.
        if !no_compatible_target(&error) || !dispatch::strip_tool_definitions(&mut request) {
          return Err(error);
        }
        let (needs_tools, attachment_kinds, attachment_sources) = dispatch::request_requirements(&request);
        let retry_slot =
          route::with_request_requirements(base_slot, needs_tools, attachment_kinds, attachment_sources);
        match self.authorize_copilot_route(route_input, retry_slot).await {
          Ok(authorized) => {
            eprintln!(
              "[affine-copilot] no tool-capable model for {}: retried without tool definitions and found {} target(s)",
              requested_slot.id,
              match &authorized.targets {
                AuthorizedRouteTargets::Byok(candidates) => candidates.len(),
                AuthorizedRouteTargets::Managed(_) => 1,
              }
            );
            authorized
          }
          Err(retry_error) => {
            // Report the first failure: its diagnostic still names the capability
            // the request asked for, and the retry was only our own fallback.
            eprintln!(
              "[affine-copilot] no tool-capable model for {} and none without tools either: {retry_error}",
              requested_slot.id
            );
            return Err(error);
          }
        }
      }
    };
    let managed_credential = resolve_managed_credential(&authorized.targets, &self.managed_token_providers).await?;
    Ok((
      authorized.config,
      authorized.slot,
      request,
      authorized.profiles,
      authorized.targets,
      managed_credential,
    ))
  }

  async fn authorize_copilot_route(
    &self,
    input: CopilotRouteCheckInput,
    slot: route::CatalogSlot,
  ) -> RuntimeResult<AuthorizedCopilotRoute> {
    let config = self.config()?;
    if !config.copilot.enabled {
      return Err(RuntimeError::invalid_state("copilot_disabled"));
    }
    let profiles = context::load_profiles(
      &self.pool().await?,
      &config,
      context::ProfileLoadInput {
        workspace_id: input.workspace_id.as_deref(),
        user_id: input.user_id.as_deref(),
        local_lease_id: input.local_lease_id.as_deref(),
        access: &input.access,
      },
    )
    .await?;
    if input.managed_target_id.is_some() && input.target_override.is_some() {
      return Err(RuntimeError::invalid_input("multiple_target_selections"));
    }
    let managed_target = context::load_managed_target(
      &config.copilot,
      &slot,
      input.built_in_route_id.as_deref(),
      input.access.managed_tier,
      input.managed_target_id.as_deref(),
    )?;
    let target_override = input.target_override.map(|target| route::TargetOverride {
      profile_id: target.profile_id,
      model_id: target.model_id,
    });
    let targets = match route::decide(route::RoutePolicyInput {
      slot: &slot,
      deployment: config.deployment,
      byok_enabled: config.copilot.byok.enabled,
      access_available: input.access.route_allowed
        || route::quota_policy(&slot, input.built_in_route_id.as_deref()) != route::QuotaPolicy::Metered,
      profiles: &profiles,
      managed_target: managed_target.as_ref(),
      target_override: target_override.as_ref(),
      target_override_managed: input.managed_target_id.is_some(),
    }) {
      route::RouteDecision::Ready(candidates) => candidates,
      route::RouteDecision::Denied(reason) => {
        let detail = route_failure_detail(
          reason,
          &slot,
          input.workspace_id.as_deref(),
          config.deployment,
          config.copilot.byok.enabled,
          &input.access,
          &profiles,
        );
        eprintln!("[affine-copilot] copilot route denied: {detail}");
        return Err(RuntimeError::invalid_input(detail));
      }
      route::RouteDecision::NoRoute(reason) => {
        let detail = route_failure_detail(
          reason,
          &slot,
          input.workspace_id.as_deref(),
          config.deployment,
          config.copilot.byok.enabled,
          &input.access,
          &profiles,
        );
        eprintln!("[affine-copilot] copilot route unavailable: {detail}");
        return Err(RuntimeError::invalid_state(detail));
      }
    };
    Ok(AuthorizedCopilotRoute {
      config,
      slot,
      profiles,
      targets,
    })
  }
}

async fn resolve_managed_credential(
  targets: &AuthorizedRouteTargets,
  cache: &ManagedTokenProviderCache,
) -> RuntimeResult<Option<Zeroizing<String>>> {
  let AuthorizedRouteTargets::Managed(target) = targets else {
    return Ok(None);
  };
  let plan = target.credential_plan.as_ref();
  let token_provider = if matches!(plan, llm_adapter::backend::CredentialPlan::GoogleOAuth { .. }) {
    Some(managed_token_provider(target, cache).await?)
  } else {
    None
  };
  dispatch::managed_credential(plan, &target.credential_config, token_provider)
    .await
    .map(Zeroizing::new)
    .map(Some)
}

async fn managed_token_provider(
  target: &ResolvedManagedTarget,
  cache: &ManagedTokenProviderCache,
) -> RuntimeResult<Arc<dyn TokenProvider>> {
  let config = serde_json::to_vec(&target.credential_config)
    .map_err(|error| RuntimeError::json("serialize managed Google profile failed", error))?;
  let cache_key = format!(
    "{}:{:?}:{}",
    target.profile_id,
    target.provider,
    hex::encode(Sha256::digest(config))
  );
  let cell = {
    let mut providers = cache
      .write()
      .map_err(|_| RuntimeError::invalid_state("managed token provider cache lock poisoned"))?;
    Arc::clone(providers.entry(cache_key).or_insert_with(|| Arc::new(OnceCell::new())))
  };
  cell
    .get_or_try_init(|| dispatch::create_google_token_provider(&target.credential_plan))
    .await
    .map(Arc::clone)
}

/// `authorize_copilot_route` reports "nothing matched" as an invalid-state error
/// whose message leads with the reason token (`no_compatible_target: slot=…`).
fn no_compatible_target(error: &RuntimeError) -> bool {
  matches!(error, RuntimeError::InvalidState(message) if message.starts_with("no_compatible_target"))
}

fn reason_name(reason: route::RouteDecisionReason) -> &'static str {
  match reason {
    route::RouteDecisionReason::ByokDisabled => "byok_disabled",
    route::RouteDecisionReason::AccessUnavailable => "access_unavailable",
    route::RouteDecisionReason::ExplicitTargetUnavailable => "target_unavailable",
    route::RouteDecisionReason::NoCompatibleTarget => "no_compatible_target",
    route::RouteDecisionReason::ManagedPresetUnavailable => "managed_preset_unavailable",
  }
}

fn profile_source_name(source: route::ProfileSource) -> &'static str {
  match source {
    route::ProfileSource::Server => "server",
    route::ProfileSource::Local => "local",
  }
}

fn deployment_name(deployment: Deployment) -> &'static str {
  match deployment {
    Deployment::Cloud => "cloud",
    Deployment::SelfHosted => "selfhosted",
  }
}

/// Diagnostics for a failed route decision.
///
/// The reason name stays the leading token (callers match on it, see
/// `mapNativeSemanticError` in the server layer), followed by the routing inputs
/// that produced it: the requested slot, the workspace the request carried, the
/// access projection, and every loaded profile with each model's capability match
/// against that slot. Without this, `no_compatible_target` is impossible to act
/// on - a wrong workspace, a disabled key and a model missing the required
/// capability all look identical from the outside.
fn route_failure_detail(
  reason: route::RouteDecisionReason,
  slot: &route::CatalogSlot,
  workspace_id: Option<&str>,
  deployment: Deployment,
  byok_enabled: bool,
  access: &crate::llm::CopilotAccessProjection,
  profiles: &[AuthorizedProviderProfile],
) -> String {
  let mut detail = format!(
    "{}: slot={} required={} workspace={} deployment={} copilot.byok.enabled={} serverByok={} localByok={} profiles={}",
    reason_name(reason),
    slot.id,
    serde_json::to_string(&slot.requirements).unwrap_or_else(|_| "<unserializable>".to_string()),
    workspace_id.unwrap_or("<none>"),
    deployment_name(deployment),
    byok_enabled,
    access.server_byok,
    access.local_byok,
    profiles.len(),
  );
  if profiles.is_empty() {
    detail.push_str(
      " (no BYOK profile was loaded for this workspace: check that the key is configured in THIS workspace, that it is enabled, and that the copilot.byok runtime policy allows it)",
    );
  }
  for (index, profile) in profiles.iter().take(ROUTE_DIAGNOSTIC_LIMIT).enumerate() {
    if index > 0 {
      detail.push_str(" |");
    }
    detail.push_str(&format!(
      " {}/{}:{}",
      profile_source_name(profile.source),
      profile.provider,
      profile.profile_id,
    ));
    for (model_index, model) in profile.models.iter().take(ROUTE_DIAGNOSTIC_LIMIT).enumerate() {
      detail.push_str(&format!(
        "{} {} enabled={} matchesSlot={} capabilities={}",
        if model_index == 0 { "" } else { "," },
        model.model_id,
        model.enabled,
        declared_model_matches(&model.capabilities, &slot.requirements),
        serde_json::to_string(&model.capabilities).unwrap_or_else(|_| "<unserializable>".to_string()),
      ));
    }
    if profile.models.len() > ROUTE_DIAGNOSTIC_LIMIT {
      detail.push_str(&format!(" (+{} more models)", profile.models.len() - ROUTE_DIAGNOSTIC_LIMIT));
    }
  }
  if profiles.len() > ROUTE_DIAGNOSTIC_LIMIT {
    detail.push_str(&format!(" | (+{} more profiles)", profiles.len() - ROUTE_DIAGNOSTIC_LIMIT));
  }
  detail
}
