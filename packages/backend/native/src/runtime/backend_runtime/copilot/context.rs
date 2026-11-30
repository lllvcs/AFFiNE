use sqlx::{FromRow, PgPool, Row};

use super::super::{LocalLeasePayload, RuntimeError, RuntimeResult, token_hash};
use crate::{
  llm::{
    CopilotAccessProjection,
    byok::{ByokPolicy, ByokProfileDefinition, local_aad, server_aad},
    route::{self, AuthorizedProviderProfile, CatalogSlot, CredentialRef, ProfileSource, ResolvedManagedTarget},
  },
  runtime::{BackendRuntimeConfig, CopilotRuntimeConfig},
};

#[derive(FromRow)]
struct ServerProfileRow {
  id: String,
  workspace_id: String,
  provider: String,
  encrypted_api_key: String,
  definition: serde_json::Value,
  sort_order: i32,
  enabled: bool,
}

pub(super) struct ProfileLoadInput<'a> {
  pub(super) workspace_id: Option<&'a str>,
  pub(super) user_id: Option<&'a str>,
  pub(super) local_lease_id: Option<&'a str>,
  pub(super) access: &'a CopilotAccessProjection,
}

pub(super) async fn load_profiles(
  pool: &PgPool,
  config: &BackendRuntimeConfig,
  input: ProfileLoadInput<'_>,
) -> RuntimeResult<Vec<AuthorizedProviderProfile>> {
  let mut profiles = Vec::new();
  // Every branch below can legitimately end with nothing to route to, and the
  // route diagnostic only reports `profiles=0`. Collect the reason while it is
  // still known, or "wrong workspace", "key disabled", "lease expired" and "not
  // entitled" stay indistinguishable from the outside.
  let mut notes: Vec<String> = Vec::new();
  let policy = config.byok_policy();
  match input.workspace_id {
    None => notes.push("the request carried no workspace id".to_string()),
    Some(workspace_id) => {
      if input.access.server_byok {
        profiles.extend(load_server_profiles(pool, workspace_id, &policy, &mut notes).await?);
      } else {
        notes.push(format!(
          "workspace {workspace_id} is not entitled to server-stored keys (serverByok=false)"
        ));
      }
    }
  }
  match (input.workspace_id, input.user_id, input.local_lease_id) {
    (Some(workspace_id), Some(user_id), Some(lease_id)) => {
      if input.access.local_byok {
        profiles.extend(load_local_profiles(pool, workspace_id, user_id, lease_id, &policy, &mut notes).await?);
      } else {
        notes.push(format!(
          "workspace {workspace_id} is not entitled to locally stored keys (localByok=false)"
        ));
      }
    }
    _ => notes.push(
      "the request carried no locally stored keys: a local lease needs the desktop app, which sends workspace, user and lease id (a browser cannot provide one, so its keys must be stored on the server)".to_string(),
    ),
  }
  if profiles.is_empty() && !notes.is_empty() {
    eprintln!(
      "[affine-copilot] no BYOK profile was loaded (workspace={} user={} lease={} serverByok={} localByok={}): {}",
      input.workspace_id.unwrap_or("<none>"),
      input.user_id.unwrap_or("<none>"),
      input.local_lease_id.unwrap_or("<none>"),
      input.access.server_byok,
      input.access.local_byok,
      notes.join(" | ")
    );
  }
  Ok(profiles)
}

async fn load_server_profiles(
  pool: &PgPool,
  workspace_id: &str,
  policy: &ByokPolicy,
  notes: &mut Vec<String>,
) -> RuntimeResult<Vec<AuthorizedProviderProfile>> {
  let rows = sqlx::query_as::<_, ServerProfileRow>(
    r#"
    SELECT id, workspace_id, provider, encrypted_api_key, definition, sort_order, enabled
    FROM ai_workspace_byok_configs
    WHERE workspace_id = $1
    ORDER BY sort_order ASC, created_at ASC
    "#,
  )
  .bind(workspace_id)
  .fetch_all(pool)
  .await
  .map_err(|error| RuntimeError::database("load authorized BYOK profiles failed", error))?;
  if rows.is_empty() {
    notes.push(format!(
      "workspace {workspace_id} has no stored BYOK key at all (ai_workspace_byok_configs is empty for it) - add the key in Settings -> Workspace -> AI while THIS workspace is open"
    ));
    return Ok(Vec::new());
  }
  let mut profiles = Vec::new();
  for row in rows {
    if !row.enabled {
      // The query used to filter these out, which made a disabled key look
      // exactly like a missing one.
      notes.push(format!(
        "stored BYOK profile {} (provider {}) is disabled - enable it in Settings -> Workspace -> AI",
        row.id, row.provider
      ));
      continue;
    }
    let definition = serde_json::from_value::<ByokProfileDefinition>(row.definition)
      .map_err(|error| RuntimeError::json("invalid stored BYOK definition", error))?;
    if !policy.allows(&row.provider, &definition.endpoint) {
      let reason = format!(
        "stored BYOK profile {} (workspace {}, provider {}) is not allowed by the copilot.byok runtime policy - check copilot.byok.enabled / allowedProviders / allowCustomEndpoint / allowPrivateEndpoint",
        row.id, row.workspace_id, row.provider
      );
      eprintln!("[affine-copilot] skipping {reason}");
      notes.push(reason);
      continue;
    }
    let aad = server_aad(
      &row.workspace_id,
      &row.id,
      &row.provider,
      definition.endpoint_identity(),
    );
    profiles.push(authorized_byok_profile(
      row.id,
      ProfileSource::Server,
      row.provider,
      definition,
      policy,
      row.sort_order,
      CredentialRef {
        encrypted: row.encrypted_api_key,
        aad,
      },
    ));
  }
  Ok(profiles)
}

async fn load_local_profiles(
  pool: &PgPool,
  workspace_id: &str,
  user_id: &str,
  lease_id: &str,
  policy: &ByokPolicy,
  notes: &mut Vec<String>,
) -> RuntimeResult<Vec<AuthorizedProviderProfile>> {
  let payload = sqlx::query(
    r#"
    SELECT payload
    FROM runtime_states
    WHERE purpose = 'copilot_byok_local_lease' AND token_hash = $1
      AND consumed_at IS NULL AND expires_at > clock_timestamp()
    "#,
  )
  .bind(token_hash(lease_id))
  .fetch_optional(pool)
  .await
  .map_err(|error| RuntimeError::database("load BYOK local lease failed", error))?
  .map(|row| row.get::<serde_json::Value, _>("payload"));
  let Some(payload) = payload else {
    notes.push(
      "the local BYOK lease is unknown, already consumed or expired - reopen the AI panel so the client requests a new one"
        .to_string(),
    );
    return Ok(Vec::new());
  };
  let payload: LocalLeasePayload =
    serde_json::from_value(payload).map_err(|error| RuntimeError::json("invalid BYOK local lease", error))?;
  if payload.workspace_id != workspace_id || payload.user_id != user_id {
    notes.push(format!(
      "the local BYOK lease belongs to workspace {} / user {}, not to this request (workspace {} / user {})",
      payload.workspace_id, payload.user_id, workspace_id, user_id
    ));
    return Ok(Vec::new());
  }
  let mut profiles = Vec::new();
  for (index, provider) in payload.providers.into_iter().enumerate() {
    if !provider.enabled {
      notes.push(format!(
        "locally stored key #{} (provider {}) is disabled",
        index, provider.provider
      ));
      continue;
    }
    if !policy.allows(&provider.provider, &provider.definition.endpoint) {
      notes.push(format!(
        "locally stored key #{} (provider {}) is not allowed by the copilot.byok runtime policy",
        index, provider.provider
      ));
      continue;
    }
    let aad = local_aad(
      workspace_id,
      user_id,
      lease_id,
      index,
      &provider.provider,
      provider.definition.endpoint_identity(),
    );
    profiles.push(authorized_byok_profile(
      format!("{lease_id}:{index}"),
      ProfileSource::Local,
      provider.provider,
      provider.definition,
      policy,
      index as i32,
      CredentialRef {
        encrypted: provider.encrypted_credential,
        aad,
      },
    ));
  }
  Ok(profiles)
}

pub(super) fn load_managed_target(
  config: &CopilotRuntimeConfig,
  slot: &CatalogSlot,
  built_in_route_id: Option<&str>,
  managed_tier: route::CopilotManagedTier,
  managed_target_id: Option<&str>,
) -> RuntimeResult<Option<ResolvedManagedTarget>> {
  let target = if let Some(target_id) = managed_target_id {
    route::managed_selected_target(built_in_route_id, target_id, managed_tier)
      .ok_or_else(|| RuntimeError::invalid_input("managed_target_unavailable"))?
  } else if let Some(target) =
    route::managed_targets(slot, built_in_route_id, managed_tier).and_then(|targets| targets.into_iter().next())
  {
    target
  } else {
    return Ok(None);
  };
  Ok(config.managed_binding(&target, slot.operation.into()).cloned())
}

fn authorized_byok_profile(
  profile_id: String,
  source: ProfileSource,
  provider: String,
  definition: ByokProfileDefinition,
  policy: &ByokPolicy,
  sort_order: i32,
  credential_ref: CredentialRef,
) -> AuthorizedProviderProfile {
  let egress_policy = policy.egress_policy(&definition.endpoint);
  AuthorizedProviderProfile {
    profile_id,
    source,
    provider,
    endpoint: definition.endpoint,
    egress_policy,
    models: definition.models,
    sort_order,
    credential_ref,
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;
  use sqlx::PgPool;
  use zeroize::Zeroizing;

  use super::*;
  use crate::{
    llm::{
      ByokCapabilityInput, ByokEndpointInput, ByokModelDeclarationInput, ByokProfileDefinitionInput,
      CreateByokLocalLeaseInput, CreateByokLocalLeaseProviderInput, CreateByokProfileInput,
    },
    runtime::{Deployment, config::CopilotByokRuntimeConfig},
  };

  fn load(config: &CopilotRuntimeConfig, target: &str) -> ResolvedManagedTarget {
    load_managed_target(
      config,
      &route::slot("chat.default").unwrap(),
      Some("Chat With AFFiNE AI"),
      route::CopilotManagedTier::Premium,
      Some(target),
    )
    .unwrap()
    .unwrap()
  }

  #[test]
  fn managed_routes_bind_api_shapes_and_profile_preferences() {
    let mut copilot: CopilotRuntimeConfig = serde_json::from_value(json!({
      "enabled": true,
      "providers": { "profiles": [
        { "id": "gateway", "type": "openrouter", "config": { "apiKey": "gateway-key" } },
        { "id": "openai", "type": "openai", "models": ["stale-model"], "config": { "apiKey": "old-key" } },
        { "id": "google", "type": "gemini", "models": ["unknown-future-model"], "config": { "apiKey": "test" } },
        { "id": "official", "type": "anthropic", "models": ["claude-sonnet-5-5"], "config": { "apiKey": "test" } },
        { "id": "vertex", "type": "anthropicVertex", "config": { "project": "test", "location": "global" } }
      ] }
    }))
    .unwrap();
    copilot.initialize_managed_routes().unwrap();
    for (id, service, model) in [
      ("luna", "openrouter", "openai/gpt-6-luna"),
      ("terra", "openrouter", "openai/gpt-6.1-terra"),
      ("gemini", "gemini", "gemini-4-hydrogen"),
      ("claude", "anthropicVertex", "claude-sonnet-5-5"),
      ("haiku", "anthropicVertex", "claude-haiku-5-5"),
    ] {
      let selected = load(&copilot, id);
      assert_eq!(selected.provider.as_str(), service);
      assert_eq!(selected.target.wire_model(), model);
    }
    for id in ["luna", "haiku"] {
      assert!(
        load_managed_target(
          &copilot,
          &route::slot("chat.default").unwrap(),
          Some("Chat With AFFiNE AI"),
          route::CopilotManagedTier::Standard,
          Some(id),
        )
        .unwrap()
        .is_some()
      );
    }
    let mut gateway_only = copilot.clone();
    gateway_only
      .providers
      .profiles
      .retain(|profile| profile.id == "gateway");
    gateway_only.initialize_managed_routes().unwrap();
    for (id, model) in [
      ("claude", "anthropic/claude-sonnet-5.5"),
      ("haiku", "anthropic/claude-haiku-5.5"),
    ] {
      assert_eq!(load(&gateway_only, id).target.wire_model(), model);
    }
    for binding in &copilot.managed_routes {
      use llm_adapter::{capability::ModelOutput, target::BackendOperation};
      assert!(!binding.resolved.capabilities.is_empty());
      for capability in &binding.resolved.capabilities {
        assert!(capability.output.iter().all(|output| match binding.operation {
          BackendOperation::Chat => matches!(output, ModelOutput::Text | ModelOutput::Object),
          BackendOperation::Structured => *output == ModelOutput::Structured,
          BackendOperation::Embedding => *output == ModelOutput::Embedding,
          BackendOperation::Rerank => *output == ModelOutput::Rerank,
          BackendOperation::Image => *output == ModelOutput::Image,
        }));
        if !matches!(binding.operation, BackendOperation::Chat | BackendOperation::Structured) {
          assert!(capability.features.is_empty());
        }
      }
    }
    copilot.providers.profiles[1].config["openaiDialect"] = json!("chat_completions");
    copilot.providers.profiles.swap(0, 1);
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").profile_id, "gateway");
    copilot.providers.profiles.swap(0, 1);
    copilot.providers.profiles[1]
      .config
      .as_object_mut()
      .unwrap()
      .remove("openaiDialect");
    copilot.providers.profiles.push(
      serde_json::from_value(json!({
        "id": "vertex-alias", "type": "anthropicVertex", "models": ["claude-sonnet-5-5"],
        "config": { "project": "test", "location": "global" }
      }))
      .unwrap(),
    );
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "claude").profile_id, "vertex-alias");
    copilot.providers.profiles.push(
      serde_json::from_value(json!({
        "id": "pinned", "type": "openai", "models": ["gpt-6-luna"], "config": { "apiKey": "pinned-key" }
      }))
      .unwrap(),
    );
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").profile_id, "pinned");
    copilot.providers.profiles[0].models.push("gpt-6-luna".into());
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").profile_id, "gateway");
    copilot.providers.profiles[0].enabled = false;
    copilot.providers.profiles[1].models.push("gpt-6-luna".into());
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").profile_id, "openai");
    let pinned = copilot.providers.profiles.len() - 1;
    copilot.providers.profiles.swap(1, pinned);
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").profile_id, "pinned");
    let frozen = load(&copilot, "luna");
    copilot.providers.profiles[1].config["apiKey"] = json!("new-key");
    assert_eq!(load(&copilot, "luna").credential_config["apiKey"], "pinned-key");
    copilot.initialize_managed_routes().unwrap();
    assert_eq!(load(&copilot, "luna").credential_config["apiKey"], "new-key");
    assert_eq!(frozen.credential_config["apiKey"], "pinned-key");
    copilot.providers.profiles[1].config["apiKey"] = json!("");
    assert!(copilot.initialize_managed_routes().is_err());
    assert_eq!(load(&copilot, "luna").credential_config["apiKey"], "new-key");
    copilot.providers.profiles.retain(|profile| profile.id == "openai");
    copilot.initialize_managed_routes().unwrap();
    let mut config = BackendRuntimeConfig {
      database_url: "postgresql://unused".into(),
      auth: Default::default(),
      invite_quota: Default::default(),
      private_key: Arc::new(Zeroizing::new(String::new())),
      deployment: Deployment::Cloud,
      copilot,
      search: Default::default(),
      redis: Default::default(),
      payment: Default::default(),
    };
    let options = super::super::options::route_options(&config, "Chat With AFFiNE AI").unwrap();
    assert_eq!(
      options
        .choices
        .iter()
        .map(|choice| choice.id.as_str())
        .collect::<Vec<_>>(),
      ["luna", "terra"]
    );
    assert_eq!(options.standard_default_target_id.as_deref(), Some("luna"));
    assert_eq!(options.premium_default_target_id.as_deref(), Some("luna"));
    config.copilot.providers.profiles[0].config["openaiDialect"] = json!("chat_completions");
    config.copilot.initialize_managed_routes().unwrap();
    assert!(
      load_managed_target(
        &config.copilot,
        &route::slot("chat.default").unwrap(),
        Some("Chat With AFFiNE AI"),
        route::CopilotManagedTier::Premium,
        Some("luna")
      )
      .unwrap()
      .is_none()
    );
    let frozen_options = super::super::options::route_options(&config, "Chat With AFFiNE AI").unwrap();
    config.copilot.providers.profiles.clear();
    assert_eq!(
      super::super::options::route_options(&config, "Chat With AFFiNE AI")
        .unwrap()
        .choices
        .len(),
      frozen_options.choices.len()
    );
    config.copilot.initialize_managed_routes().unwrap();
    let options = super::super::options::route_options(&config, "Chat With AFFiNE AI").unwrap();
    assert!(options.choices.is_empty());
    assert!(options.standard_default_target_id.is_none());
    assert!(options.premium_default_target_id.is_none());
    config.deployment = Deployment::SelfHosted;
    assert!(
      super::super::options::route_options(&config, "Chat With AFFiNE AI")
        .unwrap()
        .choices
        .is_empty()
    );
  }

  #[test]
  fn managed_embedding_endpoints_preserve_persisted_fingerprints() {
    for (provider, config, endpoint, fingerprint) in [
      (
        "gemini",
        json!({"apiKey": "test"}),
        "https://generativelanguage.googleapis.com/v1beta",
        "f8e2b5973b9bdb9430eb770bf13e08f759c9c4cbded97dbfea4c01050d32aef1",
      ),
      (
        "gemini",
        json!({"apiKey": "test", "baseURL": "https://custom.example/v1"}),
        "https://custom.example/v1",
        "47ab6847e37db8d443a5482402964bba977301e37f7ebbf065988f765c0327b6",
      ),
      (
        "geminiVertex",
        json!({"project": "affine-us", "location": "global"}),
        "https://aiplatform.googleapis.com/v1/projects/affine-us/locations/global/publishers/google",
        "f9a42da40743503700bd4806b2c337d1ebc5d4a3499b97db7956a2401e9c2fec",
      ),
      (
        "geminiVertex",
        json!({"project": "affine-us", "location": "us-central1"}),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/affine-us/locations/us-central1/publishers/google",
        "0945a331a8d982aca94191af38496db3048920c0a0b7294883af103c92089da5",
      ),
    ] {
      let mut copilot: CopilotRuntimeConfig = serde_json::from_value(json!({
        "providers": { "profiles": [{ "id": "original", "type": provider, "config": config }] }
      }))
      .unwrap();
      for revision in 0..2 {
        copilot.providers.profiles[0].id = format!("profile-{revision}");
        if copilot.providers.profiles[0].config.get("apiKey").is_some() {
          copilot.providers.profiles[0].config["apiKey"] = json!(format!("key-{revision}"));
        }
        copilot.initialize_managed_routes().unwrap();
        let slot = route::slot("index.embedding").unwrap();
        let selected = load_managed_target(&copilot, &slot, None, route::CopilotManagedTier::Standard, None)
          .unwrap()
          .unwrap();
        assert_eq!(selected.target.endpoint(), endpoint);
        let authorized = super::super::AuthorizedCopilotRoute {
          config: Arc::new(BackendRuntimeConfig {
            database_url: "postgresql://unused".into(),
            auth: Default::default(),
            invite_quota: Default::default(),
            private_key: Arc::new(Zeroizing::new(String::new())),
            deployment: Deployment::Cloud,
            copilot: copilot.clone(),
            search: Default::default(),
            redis: Default::default(),
            payment: Default::default(),
          }),
          slot,
          profiles: vec![],
          targets: route::AuthorizedRouteTargets::Managed(selected),
        };
        assert_eq!(
          super::super::target_from_route(&authorized).unwrap().fingerprint,
          fingerprint
        );
      }
    }
  }
  // The tests below need the Prisma-managed `ai_workspace_byok_configs` table, so
  // they skip unless a migrated database is reachable - same convention as
  // `tests.rs`. They exist because `profiles=0` used to be unexplainable: a
  // disabled key, a key stored in another workspace and a policy rejection all
  // produced the identical route diagnostic.

  const BYOK_TEST_SECRET: &[u8] = b"byok-profile-load-test-secret";

  async fn byok_test_context() -> Option<PgPool> {
    let database_url = std::env::var("DATABASE_URL").ok()?;
    let pool = PgPool::connect(&database_url).await.ok()?;
    // The native runtime tables (`runtime_states`, ...) come from the runtime
    // migrations, the BYOK table from the server's Prisma migrations.
    crate::runtime::migrations::migrate_runtime_tables(&pool)
      .await
      .ok()?;
    let ready: bool = sqlx::query_scalar(
      "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
       WHERE table_schema = 'public' AND table_name = 'ai_workspace_byok_configs')",
    )
    .fetch_one(&pool)
    .await
    .ok()?;
    ready.then_some(pool)
  }

  async fn insert_workspace(pool: &PgPool, suffix: &str) -> (String, String) {
    let user_id = format!("byok-load-user-{suffix}");
    let workspace_id = format!("byok-load-workspace-{suffix}");
    sqlx::query("INSERT INTO users(id,name,email) VALUES($1,'BYOK Load Test',$2)")
      .bind(&user_id)
      .bind(format!("byok-load-{suffix}@example.com"))
      .execute(pool)
      .await
      .expect("insert byok load test user");
    sqlx::query("INSERT INTO workspaces(id) VALUES($1)")
      .bind(&workspace_id)
      .execute(pool)
      .await
      .expect("insert byok load test workspace");
    (user_id, workspace_id)
  }

  async fn insert_profile(pool: &PgPool, workspace_id: &str, user_id: &str, provider: &str, enabled: bool) -> String {
    let policy = ByokPolicy::from(Deployment::SelfHosted, &CopilotByokRuntimeConfig::default());
    let profile = crate::runtime::backend_runtime::byok::create(
      pool,
      BYOK_TEST_SECRET,
      &policy,
      CreateByokProfileInput {
        workspace_id: workspace_id.to_string(),
        provider: provider.to_string(),
        name: format!("{provider} key"),
        description: None,
        credential: "sk-not-a-real-key".to_string(),
        definition: ByokProfileDefinitionInput {
          endpoint: ByokEndpointInput {
            kind: "provider_default".to_string(),
            url: None,
            dialect: None,
          },
          models: vec![ByokModelDeclarationInput {
            model_id: "gpt-4o-mini".to_string(),
            enabled: true,
            capabilities: vec![ByokCapabilityInput {
              input: vec!["text".to_string()],
              output: vec!["text".to_string()],
              features: Vec::new(),
              attachment_kinds: Vec::new(),
              attachment_sources: Vec::new(),
            }],
          }],
        },
        enabled,
        actor_user_id: user_id.to_string(),
      },
    )
    .await
    .expect("create byok profile through the real path");
    profile.profile_id
  }

  /// Every reason the loader used to swallow, in one run.
  #[tokio::test]
  async fn profile_load_names_every_reason_it_loaded_nothing() {
    let _guard = crate::runtime::migrations::DATABASE_TEST_LOCK.lock().await;
    let Some(pool) = byok_test_context().await else {
      return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let policy = ByokPolicy::from(Deployment::SelfHosted, &CopilotByokRuntimeConfig::default());

    // 1. The key was added in a different workspace: nothing at all is stored here.
    let (_, empty_workspace) = insert_workspace(&pool, &format!("empty-{suffix}")).await;
    let mut notes = Vec::new();
    let profiles = load_server_profiles(&pool, &empty_workspace, &policy, &mut notes)
      .await
      .unwrap();
    assert!(profiles.is_empty());
    assert_eq!(notes.len(), 1);
    assert!(
      notes[0].contains("has no stored BYOK key at all"),
      "unexpected note: {}",
      notes[0]
    );

    // 2. The key is there but switched off. The old query filtered
    //    `enabled = TRUE` in SQL, so this was indistinguishable from (1).
    let (user_id, disabled_workspace) = insert_workspace(&pool, &format!("disabled-{suffix}")).await;
    let disabled_profile = insert_profile(&pool, &disabled_workspace, &user_id, "openai", false).await;
    let mut notes = Vec::new();
    let profiles = load_server_profiles(&pool, &disabled_workspace, &policy, &mut notes)
      .await
      .unwrap();
    assert!(profiles.is_empty());
    assert_eq!(notes.len(), 1, "notes: {notes:?}");
    assert!(notes[0].contains(&disabled_profile), "unexpected note: {}", notes[0]);
    assert!(notes[0].contains("is disabled"), "unexpected note: {}", notes[0]);

    // 3. The deployment's policy does not allow that provider.
    let (user_id, restricted_workspace) = insert_workspace(&pool, &format!("restricted-{suffix}")).await;
    insert_profile(&pool, &restricted_workspace, &user_id, "openai", true).await;
    let restricted_policy = ByokPolicy::from(
      Deployment::SelfHosted,
      &CopilotByokRuntimeConfig {
        allowed_providers: vec!["anthropic".to_string()],
        ..Default::default()
      },
    );
    let mut notes = Vec::new();
    let profiles = load_server_profiles(&pool, &restricted_workspace, &restricted_policy, &mut notes)
      .await
      .unwrap();
    assert!(profiles.is_empty());
    assert_eq!(notes.len(), 1, "notes: {notes:?}");
    assert!(
      notes[0].contains("not allowed by the copilot.byok runtime policy"),
      "unexpected note: {}",
      notes[0]
    );

    // 4. The healthy case still loads, and reports nothing.
    let (user_id, healthy_workspace) = insert_workspace(&pool, &format!("healthy-{suffix}")).await;
    insert_profile(&pool, &healthy_workspace, &user_id, "openai", true).await;
    let mut notes = Vec::new();
    let profiles = load_server_profiles(&pool, &healthy_workspace, &policy, &mut notes)
      .await
      .unwrap();
    assert_eq!(profiles.len(), 1);
    assert!(notes.is_empty(), "notes: {notes:?}");

    for workspace in [
      empty_workspace,
      disabled_workspace,
      restricted_workspace,
      healthy_workspace,
    ] {
      sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(workspace)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("DELETE FROM users WHERE email LIKE $1")
      .bind(format!("byok-load-%{suffix}@example.com"))
      .execute(&pool)
      .await
      .unwrap();
  }

  /// The whole entry point the server calls, so the aggregate
  /// `[affine-copilot] no BYOK profile was loaded (…)` line is produced here too:
  /// run with `--nocapture` to read it.
  #[tokio::test]
  async fn load_profiles_reports_why_it_loaded_nothing() {
    let _guard = crate::runtime::migrations::DATABASE_TEST_LOCK.lock().await;
    let Some(pool) = byok_test_context().await else {
      return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (user_id, workspace_id) = insert_workspace(&pool, &format!("report-{suffix}")).await;
    insert_profile(&pool, &workspace_id, &user_id, "openai", false).await;

    let access = CopilotAccessProjection {
      route_allowed: true,
      managed_tier: crate::llm::route::CopilotManagedTier::Standard,
      server_byok: true,
      local_byok: true,
    };
    let config = BackendRuntimeConfig {
      database_url: std::env::var("DATABASE_URL").unwrap(),
      auth: Default::default(),
      invite_quota: Default::default(),
      private_key: std::sync::Arc::new(Zeroizing::new("test-private-key".to_string())),
      deployment: Deployment::SelfHosted,
      copilot: CopilotRuntimeConfig {
        enabled: true,
        byok: CopilotByokRuntimeConfig::default(),
        providers: Default::default(),
        managed_routes: Default::default(),
      },
      search: Default::default(),
      redis: Default::default(),
      payment: Default::default(),
    };

    let profiles = load_profiles(
      &pool,
      &config,
      ProfileLoadInput {
        workspace_id: Some(&workspace_id),
        user_id: Some(&user_id),
        local_lease_id: None,
        access: &access,
      },
    )
    .await
    .unwrap();

    // Self-hosted has no managed provider, and the only stored key is disabled.
    assert!(profiles.is_empty());

    sqlx::query("DELETE FROM workspaces WHERE id = $1")
      .bind(&workspace_id)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE $1")
      .bind(format!("byok-load-%{suffix}@example.com"))
      .execute(&pool)
      .await
      .unwrap();
  }

  #[tokio::test]
  async fn local_lease_rejections_are_named() {
    let _guard = crate::runtime::migrations::DATABASE_TEST_LOCK.lock().await;
    let Some(pool) = byok_test_context().await else {
      return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let policy = ByokPolicy::from(Deployment::SelfHosted, &CopilotByokRuntimeConfig::default());
    let (user_id, workspace_id) = insert_workspace(&pool, &format!("lease-{suffix}")).await;

    // An unknown, expired or already consumed lease.
    let mut notes = Vec::new();
    let profiles = load_local_profiles(
      &pool,
      &workspace_id,
      &user_id,
      &uuid::Uuid::new_v4().to_string(),
      &policy,
      &mut notes,
    )
    .await
    .unwrap();
    assert!(profiles.is_empty());
    assert_eq!(notes.len(), 1, "notes: {notes:?}");
    assert!(
      notes[0].contains("unknown, already consumed or expired"),
      "unexpected note: {}",
      notes[0]
    );

    // A lease that belongs to a different user.
    let lease = crate::runtime::backend_runtime::byok::create_local_lease(
      &pool,
      BYOK_TEST_SECRET,
      &policy,
      CreateByokLocalLeaseInput {
        workspace_id: workspace_id.clone(),
        user_id: user_id.clone(),
        providers: vec![CreateByokLocalLeaseProviderInput {
          provider: "openai".to_string(),
          name: "local key".to_string(),
          description: None,
          credential: "sk-not-a-real-key".to_string(),
          definition: ByokProfileDefinitionInput {
            endpoint: ByokEndpointInput {
              kind: "provider_default".to_string(),
              url: None,
              dialect: None,
            },
            models: vec![ByokModelDeclarationInput {
              model_id: "gpt-4o-mini".to_string(),
              enabled: true,
              capabilities: vec![ByokCapabilityInput {
                input: vec!["text".to_string()],
                output: vec!["text".to_string()],
                features: Vec::new(),
                attachment_kinds: Vec::new(),
                attachment_sources: Vec::new(),
              }],
            }],
          },
          enabled: true,
        }],
      },
    )
    .await
    .expect("create local lease through the real path");

    // The lease itself is fine when presented by its own workspace and user...
    let mut notes = Vec::new();
    let profiles = load_local_profiles(
      &pool,
      &workspace_id,
      &user_id,
      &lease.lease_id,
      &policy,
      &mut notes,
    )
    .await
    .unwrap();
    assert_eq!(profiles.len(), 1);
    assert!(notes.is_empty(), "notes: {notes:?}");

    // ...and is reported when presented from somewhere else.
    let mut notes = Vec::new();
    let profiles = load_local_profiles(
      &pool,
      &workspace_id,
      "byok-load-user-somebody-else",
      &lease.lease_id,
      &policy,
      &mut notes,
    )
    .await
    .unwrap();
    assert!(profiles.is_empty());
    assert_eq!(notes.len(), 1, "notes: {notes:?}");
    assert!(
      notes[0].contains("belongs to workspace"),
      "unexpected note: {}",
      notes[0]
    );

    sqlx::query("DELETE FROM runtime_states WHERE lookup_key LIKE $1")
      .bind(format!("%{suffix}%"))
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("DELETE FROM workspaces WHERE id = $1")
      .bind(&workspace_id)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE $1")
      .bind(format!("byok-load-%{suffix}@example.com"))
      .execute(&pool)
      .await
      .unwrap();
  }
}
