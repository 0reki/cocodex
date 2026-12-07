CREATE EXTENSION IF NOT EXISTS pgcrypto;

CREATE OR REPLACE FUNCTION set_updated_at()
RETURNS TRIGGER AS $$
BEGIN
  NEW.updated_at = now();
  RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TABLE IF NOT EXISTS portal_users (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  username TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'user',
  enabled BOOLEAN NOT NULL DEFAULT true,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

-- Users have no dollar quota: each one's limit is a share of the upstream
-- account's weekly window (see `crate::quota`).
ALTER TABLE portal_users DROP COLUMN IF EXISTS quota;
ALTER TABLE portal_users DROP COLUMN IF EXISTS used;

-- Credit grants are USD, independently expiring and consumed earliest expiry
-- first. Debt preserves the full cost of an in-flight request that exceeds
-- the remaining balance; it must be covered before more credit usage.
CREATE TABLE IF NOT EXISTS portal_user_credit_wallets (
  owner_user_id UUID PRIMARY KEY REFERENCES portal_users(id) ON DELETE CASCADE,
  debt NUMERIC(20, 8) NOT NULL DEFAULT 0 CHECK (debt >= 0)
);
CREATE TABLE IF NOT EXISTS portal_user_credit_grants (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  granted_by UUID REFERENCES portal_users(id) ON DELETE SET NULL,
  amount NUMERIC(20, 8) NOT NULL CHECK (amount > 0),
  remaining NUMERIC(20, 8) NOT NULL CHECK (remaining >= 0 AND remaining <= amount),
  expires_at TIMESTAMPTZ(6) NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_credit_grants_owner_expiry
  ON portal_user_credit_grants (owner_user_id, expires_at, id);
CREATE TABLE IF NOT EXISTS portal_user_credit_charges (
  settlement_id TEXT PRIMARY KEY,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  amount NUMERIC(20, 8) NOT NULL CHECK (amount > 0),
  request_time TIMESTAMPTZ(6) NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_credit_charges_owner_created
  ON portal_user_credit_charges (owner_user_id, created_at DESC);
CREATE TABLE IF NOT EXISTS portal_user_credit_allocations (
  settlement_id TEXT NOT NULL REFERENCES portal_user_credit_charges(settlement_id) ON DELETE CASCADE,
  grant_id UUID NOT NULL REFERENCES portal_user_credit_grants(id) ON DELETE CASCADE,
  amount NUMERIC(20, 8) NOT NULL CHECK (amount > 0),
  PRIMARY KEY (settlement_id, grant_id)
);

-- Once a user has exhausted a share, other users' later spend must not
-- make that same included allowance available a second time.
CREATE TABLE IF NOT EXISTS upstream_account_exhausted_user_shares (
  account_id TEXT NOT NULL,
  reset_at BIGINT NOT NULL,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  limit_percent DOUBLE PRECISION NOT NULL,
  PRIMARY KEY (account_id, reset_at, owner_user_id)
);

CREATE INDEX IF NOT EXISTS idx_portal_users_role ON portal_users (role);
CREATE INDEX IF NOT EXISTS idx_portal_users_enabled ON portal_users (enabled);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_portal_users ON portal_users;
CREATE TRIGGER trg_set_updated_at_on_portal_users
  BEFORE UPDATE ON portal_users
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();

CREATE TABLE IF NOT EXISTS portal_user_invitations (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  token_hash TEXT NOT NULL UNIQUE,
  invited_by_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  registered_user_id UUID REFERENCES portal_users(id) ON DELETE SET NULL,
  expires_at TIMESTAMPTZ(6) NOT NULL,
  used_at TIMESTAMPTZ(6),
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_portal_user_invitations_available
  ON portal_user_invitations (expires_at)
  WHERE used_at IS NULL;

CREATE TABLE IF NOT EXISTS openai_accounts (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  -- One ChatGPT account logs in once per platform: same email and account_id
  -- across those rows, so email is not unique; (account_id, platform) is.
  email TEXT NOT NULL,
  account_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'inactive',
  platform VARCHAR(32) NOT NULL DEFAULT 'all',
  id_token TEXT NOT NULL,
  access_token TEXT NOT NULL,
  refresh_token TEXT NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

ALTER TABLE openai_accounts
  ADD COLUMN IF NOT EXISTS platform VARCHAR(32) NOT NULL DEFAULT 'all';

-- The same account may hold one login per platform, so email is no longer
-- unique; uniqueness is (account_id, platform).
ALTER TABLE openai_accounts
  DROP CONSTRAINT IF EXISTS openai_accounts_email_key;
DROP INDEX IF EXISTS openai_accounts_email_key;
CREATE UNIQUE INDEX IF NOT EXISTS uq_openai_accounts_account_platform
  ON openai_accounts (account_id, (LOWER(TRIM(COALESCE(platform, 'all')))));

CREATE INDEX IF NOT EXISTS idx_openai_accounts_account_id
  ON openai_accounts (account_id);
CREATE INDEX IF NOT EXISTS idx_openai_accounts_status
  ON openai_accounts (status);
CREATE INDEX IF NOT EXISTS idx_openai_accounts_platform
  ON openai_accounts (platform);
DROP INDEX IF EXISTS uq_openai_accounts_single_active;
CREATE UNIQUE INDEX IF NOT EXISTS uq_openai_accounts_single_active_per_platform
  ON openai_accounts ((LOWER(TRIM(status))), (LOWER(TRIM(platform))))
  WHERE LOWER(TRIM(status)) = 'active';
CREATE INDEX IF NOT EXISTS idx_openai_accounts_updated_at
  ON openai_accounts (updated_at DESC);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_openai_accounts ON openai_accounts;
CREATE TRIGGER trg_set_updated_at_on_openai_accounts
  BEFORE UPDATE ON openai_accounts
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();

-- Users are assigned a ChatGPT account (`openai_accounts.account_id`), not a
-- single row: one ChatGPT account is logged in once per client platform.
CREATE TABLE IF NOT EXISTS portal_user_upstream_assignments (
  owner_user_id UUID PRIMARY KEY REFERENCES portal_users(id) ON DELETE CASCADE,
  account_id TEXT NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

ALTER TABLE portal_user_upstream_assignments
  ADD COLUMN IF NOT EXISTS account_id TEXT;
DO $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM information_schema.columns
    WHERE table_schema = current_schema()
      AND table_name = 'portal_user_upstream_assignments'
      AND column_name = 'source_account_id'
  ) THEN
    UPDATE portal_user_upstream_assignments AS assignments
    SET account_id = accounts.account_id
    FROM openai_accounts AS accounts
    WHERE accounts.id = assignments.source_account_id
      AND assignments.account_id IS NULL;
    DELETE FROM portal_user_upstream_assignments WHERE account_id IS NULL;
    ALTER TABLE portal_user_upstream_assignments DROP COLUMN source_account_id;
  END IF;
END
$$;
ALTER TABLE portal_user_upstream_assignments
  ALTER COLUMN account_id SET NOT NULL;

CREATE INDEX IF NOT EXISTS idx_portal_user_upstream_assignments_account
  ON portal_user_upstream_assignments (account_id);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_portal_user_upstream_assignments
  ON portal_user_upstream_assignments;
CREATE TRIGGER trg_set_updated_at_on_portal_user_upstream_assignments
  BEFORE UPDATE ON portal_user_upstream_assignments
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();

-- Weekly upstream quota per ChatGPT account. Each assigned user may consume
-- at most a fixed share of `used_percent`, split by recorded usage.
CREATE TABLE IF NOT EXISTS upstream_account_quota_windows (
  account_id TEXT PRIMARY KEY,
  reset_at BIGINT NOT NULL,
  used_percent NUMERIC(12, 8) NOT NULL,
  synced_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS upstream_account_user_usage (
  account_id TEXT NOT NULL,
  reset_at BIGINT NOT NULL,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  usage_amount NUMERIC(20, 8) NOT NULL DEFAULT 0,
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  PRIMARY KEY (account_id, reset_at, owner_user_id)
);

ALTER TABLE upstream_account_quota_windows ADD COLUMN IF NOT EXISTS exhausted_until BIGINT;

CREATE TABLE IF NOT EXISTS upstream_account_quota_settlements (
  settlement_id TEXT PRIMARY KEY,
  account_id TEXT NOT NULL,
  reset_at BIGINT NOT NULL,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  usage_amount NUMERIC(20, 8) NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_upstream_account_quota_settlements_created
  ON upstream_account_quota_settlements (created_at);

-- Carry the per-row quota tables over to per-account ones, dropping the
-- spark pool and the carry-in bookkeeping.
DO $$
BEGIN
  IF to_regclass(current_schema() || '.upstream_quota_windows') IS NOT NULL THEN
    INSERT INTO upstream_account_quota_windows (account_id, reset_at, used_percent)
    SELECT DISTINCT ON (accounts.account_id)
      accounts.account_id, windows.reset_at, windows.used_percent
    FROM upstream_quota_windows AS windows
    JOIN openai_accounts AS accounts ON accounts.id = windows.source_account_id
    WHERE windows.quota_pool = 'standard'
    ORDER BY accounts.account_id, windows.reset_at DESC, windows.used_percent DESC
    ON CONFLICT (account_id) DO NOTHING;
  END IF;
  IF to_regclass(current_schema() || '.upstream_user_window_usage') IS NOT NULL THEN
    INSERT INTO upstream_account_user_usage (
      account_id, reset_at, owner_user_id, usage_amount
    )
    SELECT accounts.account_id, usage.reset_at, usage.owner_user_id,
      SUM(usage.usage_amount)
    FROM upstream_user_window_usage AS usage
    JOIN openai_accounts AS accounts ON accounts.id = usage.source_account_id
    WHERE usage.quota_pool = 'standard'
    GROUP BY 1, 2, 3
    ON CONFLICT (account_id, reset_at, owner_user_id) DO NOTHING;
  END IF;
END
$$;
DROP TABLE IF EXISTS upstream_quota_settlements;
DROP TABLE IF EXISTS upstream_user_window_usage;
DROP TABLE IF EXISTS upstream_quota_windows;

-- API keys are gone.
DROP TABLE IF EXISTS model_response_log_hourly_rollups;
DROP TABLE IF EXISTS api_keys CASCADE;

CREATE TABLE IF NOT EXISTS codex_client_refresh_tokens (
  token_hash TEXT PRIMARY KEY,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  email TEXT NOT NULL,
  expires_at TIMESTAMPTZ(6) NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

-- Access tokens are bound to a session and only honoured while the session
-- still holds an unexpired refresh token.
ALTER TABLE codex_client_refresh_tokens
  ADD COLUMN IF NOT EXISTS session_id TEXT;
CREATE INDEX IF NOT EXISTS idx_codex_client_refresh_tokens_session
  ON codex_client_refresh_tokens (session_id);

CREATE INDEX IF NOT EXISTS idx_codex_client_refresh_tokens_owner
  ON codex_client_refresh_tokens (owner_user_id);
ALTER TABLE codex_client_refresh_tokens DROP COLUMN IF EXISTS api_key_id;
CREATE INDEX IF NOT EXISTS idx_codex_client_refresh_tokens_expires
  ON codex_client_refresh_tokens (expires_at);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_codex_client_refresh_tokens
  ON codex_client_refresh_tokens;
CREATE TRIGGER trg_set_updated_at_on_codex_client_refresh_tokens
  BEFORE UPDATE ON codex_client_refresh_tokens
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();

CREATE TABLE IF NOT EXISTS model_response_logs (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  settlement_id TEXT NOT NULL DEFAULT gen_random_uuid()::text UNIQUE,
  intent_id TEXT,
  is_final BOOLEAN,
  stream_end_reason TEXT,
  path TEXT NOT NULL,
  model_id TEXT,
  -- The `/v1` API key a request used (`gateway_api_keys.id`); older rows
  -- may name keys of the old, dropped `api_keys`.
  key_id UUID,
  owner_user_id UUID REFERENCES portal_users(id) ON DELETE SET NULL,
  service_tier TEXT,
  status_code INTEGER,
  ttfb_ms INTEGER,
  latency_ms INTEGER,
  tokens_info JSONB,
  total_tokens INTEGER,
  cost NUMERIC(20, 8),
  error_code TEXT,
  error_message TEXT,
  request_time TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);

-- The model the client asked for, the model that served the request, and the
-- length of the upstream turn state. `model_id` keeps the billed model.
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS requested_model TEXT;
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS used_model TEXT;
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS turn_state_len INTEGER;
-- The prompt cache key a turn went upstream with, as a short fingerprint
-- (never the key itself), and who named it: `client`, or `gateway` when the
-- gateway derived one for a `/v1` request that named none. Upstream keeps a
-- prompt's cache with this key, so a turn that misses the cache can be told
-- apart from one whose key changed.
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS cache_key TEXT;
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS cache_key_source TEXT;
-- Time to the first generated token (not the first byte); with `latency_ms`
-- and the output tokens it gives the generation speed.
ALTER TABLE model_response_logs
  ADD COLUMN IF NOT EXISTS ttft_ms INTEGER;

CREATE INDEX IF NOT EXISTS idx_model_response_logs_request_time
  ON model_response_logs (request_time DESC, id DESC);
DROP INDEX IF EXISTS idx_model_response_logs_key_request_time;
CREATE INDEX IF NOT EXISTS idx_model_response_logs_owner_request_time
  ON model_response_logs (owner_user_id, request_time DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_model_response_logs_model_id
  ON model_response_logs (model_id, request_time DESC, id DESC);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_model_response_logs
  ON model_response_logs;
CREATE TRIGGER trg_set_updated_at_on_model_response_logs
  BEFORE UPDATE ON model_response_logs
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();


DROP TRIGGER IF EXISTS trg_upsert_model_response_log_hourly_rollup
  ON model_response_logs;
DROP FUNCTION IF EXISTS upsert_model_response_log_hourly_rollup();

-- Hourly usage per portal user and model, maintained by settlement batches.
CREATE TABLE IF NOT EXISTS model_response_log_owner_hourly_rollups (
  hour_bucket TIMESTAMPTZ(6) NOT NULL,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  model_id TEXT NOT NULL,
  request_count BIGINT NOT NULL DEFAULT 0,
  total_tokens BIGINT NOT NULL DEFAULT 0,
  total_cost NUMERIC(20, 8) NOT NULL DEFAULT 0,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  PRIMARY KEY (hour_bucket, owner_user_id, model_id)
);

CREATE INDEX IF NOT EXISTS idx_model_response_log_owner_rollups_owner_hour
  ON model_response_log_owner_hourly_rollups (owner_user_id, hour_bucket DESC);
CREATE INDEX IF NOT EXISTS idx_model_response_log_owner_rollups_model_hour
  ON model_response_log_owner_hourly_rollups (model_id, hour_bucket DESC);

-- One-time backfill from existing logs; later rows come from settlements.
DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM model_response_log_owner_hourly_rollups) THEN
    INSERT INTO model_response_log_owner_hourly_rollups (
      hour_bucket, owner_user_id, model_id, request_count, total_tokens, total_cost
    )
    SELECT
      date_trunc('hour', request_time),
      owner_user_id,
      COALESCE(NULLIF(BTRIM(model_id), ''), 'unknown'),
      COUNT(*),
      SUM(COALESCE(total_tokens, 0)),
      SUM(COALESCE(cost, 0))
    FROM model_response_logs
    WHERE owner_user_id IS NOT NULL
    GROUP BY 1, 2, 3;
  END IF;
END
$$;

-- Which portal user each ChatGPT conversation belongs to. Users sharing one
-- upstream account would otherwise see and open each other's conversations;
-- a conversation is bound to the user whose request first names it.
CREATE TABLE IF NOT EXISTS conversation_owners (
  conversation_id TEXT PRIMARY KEY,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  account_id TEXT NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_conversation_owners_owner
  ON conversation_owners (owner_user_id);

-- The same for ChatGPT projects (`g-p-` gizmos): bound to the user who
-- created one through the gateway; older ones belong to no one.
CREATE TABLE IF NOT EXISTS project_owners (
  project_id TEXT PRIMARY KEY,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  account_id TEXT NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_project_owners_owner
  ON project_owners (owner_user_id);

-- Quota profiles: what a user may consume, set by an admin. A user takes
-- the values of their profile (the default one when none is set), overridden
-- key by key by `portal_users.quota_overrides`. A NULL feature limit means
-- the gateway sets none of its own; the upstream account's still applies.
CREATE TABLE IF NOT EXISTS quota_profiles (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  name TEXT NOT NULL UNIQUE,
  is_default BOOLEAN NOT NULL DEFAULT false,
  weekly_share_percent DOUBLE PRECISION NOT NULL DEFAULT 25,
  deep_research_limit INTEGER,
  image_gen_limit INTEGER,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
-- Messages to Pro models (`gpt-*-pro`), which have their own weekly pool.
ALTER TABLE quota_profiles ADD COLUMN IF NOT EXISTS pro_message_limit INTEGER;
CREATE UNIQUE INDEX IF NOT EXISTS idx_quota_profiles_one_default
  ON quota_profiles (is_default) WHERE is_default;
INSERT INTO quota_profiles (name, is_default)
SELECT '默认', true
WHERE NOT EXISTS (SELECT 1 FROM quota_profiles WHERE is_default);

DROP TRIGGER IF EXISTS trg_set_updated_at_on_quota_profiles ON quota_profiles;
CREATE TRIGGER trg_set_updated_at_on_quota_profiles
  BEFORE UPDATE ON quota_profiles
  FOR EACH ROW
  EXECUTE FUNCTION set_updated_at();

ALTER TABLE portal_users
  ADD COLUMN IF NOT EXISTS quota_profile_id UUID
    REFERENCES quota_profiles(id) ON DELETE SET NULL;
-- Keys present here override the profile: `weeklySharePercent`,
-- `deepResearchLimit`, `imageGenLimit`, `proMessageLimit` (a null limit
-- overrides to none).
ALTER TABLE portal_users
  ADD COLUMN IF NOT EXISTS quota_overrides JSONB NOT NULL DEFAULT '{}'::jsonb;

-- One row per use of a counted ChatGPT feature (Deep Research, image
-- generation, a Pro model message), counted over its rolling window.
CREATE TABLE IF NOT EXISTS feature_usage (
  id BIGSERIAL PRIMARY KEY,
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  account_id TEXT NOT NULL,
  feature TEXT NOT NULL,
  conversation_id TEXT,
  used_at TIMESTAMPTZ(6) NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_feature_usage_owner_feature_time
  ON feature_usage (owner_user_id, feature, used_at DESC);

-- API keys for the OpenAI-compatible `/v1` API. Not `api_keys`: that name
-- belonged to the old keys, which this file still drops. Only the SHA-256 of
-- a key is kept; the key itself is shown once, when it is created.
CREATE TABLE IF NOT EXISTS gateway_api_keys (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  owner_user_id UUID NOT NULL REFERENCES portal_users(id) ON DELETE CASCADE,
  name TEXT NOT NULL DEFAULT '',
  key_hash TEXT NOT NULL UNIQUE,
  key_hint TEXT NOT NULL,
  created_at TIMESTAMPTZ(6) NOT NULL DEFAULT now(),
  last_used_at TIMESTAMPTZ(6),
  revoked_at TIMESTAMPTZ(6)
);
CREATE INDEX IF NOT EXISTS idx_gateway_api_keys_owner
  ON gateway_api_keys (owner_user_id, created_at DESC);
