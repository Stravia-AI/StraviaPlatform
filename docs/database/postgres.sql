-- Stravia postgres final-state schema
-- Generated on PostgreSQL 18.7 by applying CE baseline migrations 0001..0015
-- (migrations/postgres-v2/) to an isolated database and running pg_dump.
-- DBA review artifact only; initialize deployments with the server migrations.
-- SQLx migration history and business data are intentionally omitted.
-- Regenerate: apply migrations/postgres-v2/0001..0015 on PostgreSQL 18, then PGTZ=UTC pg_dump --schema-only --no-owner --no-privileges --no-tablespaces

--
-- PostgreSQL database dump
--



SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: btree_gin; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS btree_gin WITH SCHEMA public;


--
-- Name: EXTENSION btree_gin; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION btree_gin IS 'support for indexing common datatypes in GIN';


--
-- Name: btree_gist; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS btree_gist WITH SCHEMA public;


--
-- Name: EXTENSION btree_gist; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION btree_gist IS 'support for indexing common datatypes in GiST';


--
-- Name: pg_trgm; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;


--
-- Name: EXTENSION pg_trgm; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION pg_trgm IS 'text similarity measurement and index searching based on trigrams';


--
-- Name: ensure_observation_projection(regclass, regclass); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.ensure_observation_projection(parent regclass, child regclass) RETURNS void
    LANGUAGE plpgsql
    AS $$
    DECLARE
        handler regproc;
    BEGIN
        IF parent='observation_events'::regclass THEN
            handler := 'sync_observation_event_key'::regproc;
        ELSIF parent='interaction_observations'::regclass THEN
            handler := 'sync_observation_member'::regproc;
        ELSE
            RAISE EXCEPTION 'unexpected observation parent %', parent;
        END IF;
        IF NOT EXISTS (SELECT FROM pg_inherits WHERE inhparent=parent AND inhrelid=child AND NOT inhdetachpending) THEN
            RAISE EXCEPTION 'not an active partition: %', child;
        END IF;
        IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=child AND tgname='observation_projection') THEN
            EXECUTE format('CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON %s
                FOR EACH ROW EXECUTE FUNCTION %s()',child,handler);
        END IF;
        -- tgtype 29 = ROW | INSERT | DELETE | UPDATE，不能有 WHEN 或 UPDATE OF 限制。
        IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=child AND tgname='observation_projection'
            AND tgfoid=handler AND tgtype=29 AND tgenabled='O' AND tgqual IS NULL AND tgattr=''::int2vector) THEN
            RAISE EXCEPTION 'invalid projection trigger on %', child;
        END IF;
    END $$;


--
-- Name: sync_observation_event_key(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.sync_observation_event_key() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
    BEGIN
        IF TG_OP = 'UPDATE' AND (OLD.sequence,OLD.partition_day) = (NEW.sequence,NEW.partition_day) THEN
            RETURN NULL;
        END IF;
        IF TG_OP <> 'INSERT' THEN
            DELETE FROM observation_event_keys WHERE sequence=OLD.sequence AND partition_day=OLD.partition_day;
        END IF;
        IF TG_OP <> 'DELETE' THEN
            INSERT INTO observation_event_keys VALUES (NEW.sequence,NEW.partition_day);
        END IF;
        RETURN NULL;
    END $$;


--
-- Name: sync_observation_member(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.sync_observation_member() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
    BEGIN
        IF TG_OP = 'UPDATE' THEN
            IF (OLD.partition_day,OLD.id,OLD.root_id,OLD.project_id,OLD.principal,OLD.last_active_at)
                IS DISTINCT FROM (NEW.partition_day,NEW.id,NEW.root_id,NEW.project_id,NEW.principal,NEW.last_active_at) THEN
                UPDATE observation_member_index SET partition_day=NEW.partition_day,id=NEW.id,
                    root_id=NEW.root_id,project_id=NEW.project_id,principal=NEW.principal,last_active_at=NEW.last_active_at
                WHERE partition_day=OLD.partition_day AND id=OLD.id;
            END IF;
        ELSIF TG_OP = 'DELETE' THEN
            DELETE FROM observation_member_index WHERE partition_day=OLD.partition_day AND id=OLD.id;
        ELSE
            INSERT INTO observation_member_index VALUES
                (NEW.partition_day,NEW.id,NEW.root_id,NEW.project_id,NEW.principal,NEW.last_active_at);
        END IF;
        RETURN NULL;
    END $$;


SET default_table_access_method = heap;

--
-- Name: admin_identity; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.admin_identity (
    singleton_id smallint NOT NULL,
    username text,
    password_hash text,
    jwt_secret text NOT NULL,
    credential_revision bigint DEFAULT 1 NOT NULL,
    CONSTRAINT admin_identity_check CHECK (((username IS NULL) = (password_hash IS NULL))),
    CONSTRAINT admin_identity_credential_revision_check CHECK ((credential_revision > 0)),
    CONSTRAINT admin_identity_singleton_id_check CHECK ((singleton_id = 1))
);


--
-- Name: admin_sessions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.admin_sessions (
    id text NOT NULL,
    identity_id smallint DEFAULT 1 NOT NULL,
    credential_revision bigint NOT NULL,
    refresh_hash text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked boolean DEFAULT false NOT NULL,
    CONSTRAINT admin_sessions_identity_id_check CHECK ((identity_id = 1))
);


--
-- Name: agent_definition_configs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.agent_definition_configs (
    definition_id text NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    model_id text,
    thinking_level text,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT agent_definition_configs_thinking_level_check CHECK (((thinking_level IS NULL) OR (thinking_level = ANY (ARRAY['off'::text, 'minimal'::text, 'low'::text, 'medium'::text, 'high'::text, 'xhigh'::text, 'max'::text]))))
);


--
-- Name: agent_definition_revisions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.agent_definition_revisions (
    definition_id text NOT NULL,
    slug text NOT NULL,
    version bigint NOT NULL,
    spec_hash text NOT NULL,
    spec_json jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT agent_definition_revisions_spec_json_check CHECK ((jsonb_typeof(spec_json) = 'object'::text)),
    CONSTRAINT agent_definition_revisions_version_check CHECK ((version > 0))
);


--
-- Name: api_keys; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.api_keys (
    id text NOT NULL,
    token text NOT NULL,
    name text NOT NULL,
    project_id text DEFAULT 'default'::text NOT NULL,
    owner_user_id text,
    is_enabled boolean DEFAULT true NOT NULL,
    transparent_injection_enabled boolean DEFAULT false NOT NULL,
    history_recall_enabled boolean DEFAULT false NOT NULL,
    rpm_limit integer,
    spend_limit_nanos bigint,
    expires_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT api_keys_rpm_limit_check CHECK (((rpm_limit IS NULL) OR (rpm_limit > 0))),
    CONSTRAINT api_keys_spend_limit_nanos_check CHECK (((spend_limit_nanos IS NULL) OR (spend_limit_nanos > 0)))
);
ALTER TABLE ONLY public.api_keys ALTER COLUMN project_id SET STATISTICS 1000;
ALTER TABLE ONLY public.api_keys ALTER COLUMN owner_user_id SET STATISTICS 1000;


--
-- Name: artifact_derivatives; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_derivatives (
    source_artifact_id text NOT NULL,
    derivative_kind text NOT NULL,
    scope_principal text NOT NULL,
    derivative_key text NOT NULL,
    derivative_artifact_id text NOT NULL,
    stt_route_id text,
    params_hash text,
    audio_duration_ms bigint,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT artifact_derivatives_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT artifact_derivatives_check CHECK ((((derivative_kind = 'media'::text) AND (stt_route_id IS NULL) AND (params_hash IS NULL) AND (audio_duration_ms IS NULL)) OR ((derivative_kind = 'audio_transcript'::text) AND (stt_route_id IS NOT NULL) AND (params_hash IS NOT NULL)))),
    CONSTRAINT artifact_derivatives_derivative_key_check CHECK ((length(btrim(derivative_key)) > 0)),
    CONSTRAINT artifact_derivatives_derivative_kind_check CHECK ((derivative_kind = ANY (ARRAY['media'::text, 'audio_transcript'::text]))),
    CONSTRAINT artifact_derivatives_params_hash_check CHECK (((params_hash IS NULL) OR (length(btrim(params_hash)) > 0))),
    CONSTRAINT artifact_derivatives_scope_principal_check CHECK ((length(btrim(scope_principal)) > 0)),
    CONSTRAINT artifact_derivatives_stt_route_id_check CHECK (((stt_route_id IS NULL) OR (length(btrim(stt_route_id)) > 0)))
);


--
-- Name: artifact_download_grants; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifact_download_grants (
    token_hash text NOT NULL,
    artifact_id text NOT NULL,
    expires_at timestamp with time zone NOT NULL
);


--
-- Name: artifacts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.artifacts (
    id text NOT NULL,
    principal text NOT NULL,
    mime_type text NOT NULL,
    size bigint NOT NULL,
    backend_key text NOT NULL,
    state text NOT NULL,
    is_staged boolean GENERATED ALWAYS AS ((state = 'staging'::text)),
    storage_backend text DEFAULT 'internal'::text NOT NULL,
    storage_endpoint text,
    storage_bucket text,
    content_digest text,
    staging_expires_at timestamp with time zone,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT artifacts_check CHECK (((state = 'staging'::text) OR (staging_expires_at IS NULL))),
    CONSTRAINT artifacts_size_check CHECK ((size >= 0)),
    CONSTRAINT artifacts_state_check CHECK ((state = ANY (ARRAY['staging'::text, 'ready'::text])))
);


--
-- Name: audit_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events (
    occurred_at timestamp with time zone DEFAULT now() NOT NULL,
    event_id uuid DEFAULT uuidv7() NOT NULL,
    tenant_id text DEFAULT 'default'::text NOT NULL,
    project_id text,
    actor_kind text NOT NULL,
    actor_id text,
    actor_label text,
    session_id text,
    client_ip inet,
    user_agent text,
    domain text NOT NULL,
    action text NOT NULL,
    outcome text NOT NULL,
    error_code text,
    reason text,
    target_kind text,
    target_id text,
    target_label text,
    changes_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    request_id text,
    CONSTRAINT audit_events_action_check CHECK ((length(btrim(action)) > 0)),
    CONSTRAINT audit_events_actor_id_check CHECK (((actor_id IS NULL) OR (length(btrim(actor_id)) > 0))),
    CONSTRAINT audit_events_actor_kind_check CHECK ((actor_kind = ANY (ARRAY['admin'::text, 'member'::text, 'end_user'::text, 'api_key'::text, 'cli'::text, 'system'::text]))),
    CONSTRAINT audit_events_changes_json_check CHECK ((jsonb_typeof(changes_json) = 'object'::text)),
    CONSTRAINT audit_events_domain_check CHECK ((length(btrim(domain)) > 0)),
    CONSTRAINT audit_events_outcome_check CHECK ((outcome = ANY (ARRAY['succeeded'::text, 'denied'::text, 'failed'::text]))),
    CONSTRAINT audit_events_project_id_check CHECK (((project_id IS NULL) OR (length(btrim(project_id)) > 0))),
    CONSTRAINT audit_events_target_id_check CHECK (((target_id IS NULL) OR (length(btrim(target_id)) > 0))),
    CONSTRAINT audit_events_target_kind_check CHECK (((target_kind IS NULL) OR (length(btrim(target_kind)) > 0))),
    CONSTRAINT audit_events_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
PARTITION BY RANGE (occurred_at);
ALTER TABLE ONLY public.audit_events ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events ALTER COLUMN project_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events ALTER COLUMN action SET STATISTICS 1000;


--
-- Name: audit_events_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_p202612 (
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    event_id uuid DEFAULT uuidv7() CONSTRAINT audit_events_event_id_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT audit_events_tenant_id_not_null NOT NULL,
    project_id text,
    actor_kind text CONSTRAINT audit_events_actor_kind_not_null NOT NULL,
    actor_id text,
    actor_label text,
    session_id text,
    client_ip inet,
    user_agent text,
    domain text CONSTRAINT audit_events_domain_not_null NOT NULL,
    action text CONSTRAINT audit_events_action_not_null NOT NULL,
    outcome text CONSTRAINT audit_events_outcome_not_null NOT NULL,
    error_code text,
    reason text,
    target_kind text,
    target_id text,
    target_label text,
    changes_json jsonb DEFAULT '{}'::jsonb CONSTRAINT audit_events_changes_json_not_null NOT NULL,
    request_id text,
    CONSTRAINT audit_events_action_check CHECK ((length(btrim(action)) > 0)),
    CONSTRAINT audit_events_actor_id_check CHECK (((actor_id IS NULL) OR (length(btrim(actor_id)) > 0))),
    CONSTRAINT audit_events_actor_kind_check CHECK ((actor_kind = ANY (ARRAY['admin'::text, 'member'::text, 'end_user'::text, 'api_key'::text, 'cli'::text, 'system'::text]))),
    CONSTRAINT audit_events_changes_json_check CHECK ((jsonb_typeof(changes_json) = 'object'::text)),
    CONSTRAINT audit_events_domain_check CHECK ((length(btrim(domain)) > 0)),
    CONSTRAINT audit_events_outcome_check CHECK ((outcome = ANY (ARRAY['succeeded'::text, 'denied'::text, 'failed'::text]))),
    CONSTRAINT audit_events_project_id_check CHECK (((project_id IS NULL) OR (length(btrim(project_id)) > 0))),
    CONSTRAINT audit_events_target_id_check CHECK (((target_id IS NULL) OR (length(btrim(target_id)) > 0))),
    CONSTRAINT audit_events_target_kind_check CHECK (((target_kind IS NULL) OR (length(btrim(target_kind)) > 0))),
    CONSTRAINT audit_events_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
WITH (fillfactor='100', autovacuum_vacuum_insert_scale_factor='0.05');
ALTER TABLE ONLY public.audit_events_p202612 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202612 ALTER COLUMN project_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202612 ALTER COLUMN action SET STATISTICS 1000;


--
-- Name: audit_events_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_p202701 (
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    event_id uuid DEFAULT uuidv7() CONSTRAINT audit_events_event_id_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT audit_events_tenant_id_not_null NOT NULL,
    project_id text,
    actor_kind text CONSTRAINT audit_events_actor_kind_not_null NOT NULL,
    actor_id text,
    actor_label text,
    session_id text,
    client_ip inet,
    user_agent text,
    domain text CONSTRAINT audit_events_domain_not_null NOT NULL,
    action text CONSTRAINT audit_events_action_not_null NOT NULL,
    outcome text CONSTRAINT audit_events_outcome_not_null NOT NULL,
    error_code text,
    reason text,
    target_kind text,
    target_id text,
    target_label text,
    changes_json jsonb DEFAULT '{}'::jsonb CONSTRAINT audit_events_changes_json_not_null NOT NULL,
    request_id text,
    CONSTRAINT audit_events_action_check CHECK ((length(btrim(action)) > 0)),
    CONSTRAINT audit_events_actor_id_check CHECK (((actor_id IS NULL) OR (length(btrim(actor_id)) > 0))),
    CONSTRAINT audit_events_actor_kind_check CHECK ((actor_kind = ANY (ARRAY['admin'::text, 'member'::text, 'end_user'::text, 'api_key'::text, 'cli'::text, 'system'::text]))),
    CONSTRAINT audit_events_changes_json_check CHECK ((jsonb_typeof(changes_json) = 'object'::text)),
    CONSTRAINT audit_events_domain_check CHECK ((length(btrim(domain)) > 0)),
    CONSTRAINT audit_events_outcome_check CHECK ((outcome = ANY (ARRAY['succeeded'::text, 'denied'::text, 'failed'::text]))),
    CONSTRAINT audit_events_project_id_check CHECK (((project_id IS NULL) OR (length(btrim(project_id)) > 0))),
    CONSTRAINT audit_events_target_id_check CHECK (((target_id IS NULL) OR (length(btrim(target_id)) > 0))),
    CONSTRAINT audit_events_target_kind_check CHECK (((target_kind IS NULL) OR (length(btrim(target_kind)) > 0))),
    CONSTRAINT audit_events_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
WITH (fillfactor='100', autovacuum_vacuum_insert_scale_factor='0.05');
ALTER TABLE ONLY public.audit_events_p202701 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202701 ALTER COLUMN project_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202701 ALTER COLUMN action SET STATISTICS 1000;


--
-- Name: audit_events_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_p202702 (
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    event_id uuid DEFAULT uuidv7() CONSTRAINT audit_events_event_id_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT audit_events_tenant_id_not_null NOT NULL,
    project_id text,
    actor_kind text CONSTRAINT audit_events_actor_kind_not_null NOT NULL,
    actor_id text,
    actor_label text,
    session_id text,
    client_ip inet,
    user_agent text,
    domain text CONSTRAINT audit_events_domain_not_null NOT NULL,
    action text CONSTRAINT audit_events_action_not_null NOT NULL,
    outcome text CONSTRAINT audit_events_outcome_not_null NOT NULL,
    error_code text,
    reason text,
    target_kind text,
    target_id text,
    target_label text,
    changes_json jsonb DEFAULT '{}'::jsonb CONSTRAINT audit_events_changes_json_not_null NOT NULL,
    request_id text,
    CONSTRAINT audit_events_action_check CHECK ((length(btrim(action)) > 0)),
    CONSTRAINT audit_events_actor_id_check CHECK (((actor_id IS NULL) OR (length(btrim(actor_id)) > 0))),
    CONSTRAINT audit_events_actor_kind_check CHECK ((actor_kind = ANY (ARRAY['admin'::text, 'member'::text, 'end_user'::text, 'api_key'::text, 'cli'::text, 'system'::text]))),
    CONSTRAINT audit_events_changes_json_check CHECK ((jsonb_typeof(changes_json) = 'object'::text)),
    CONSTRAINT audit_events_domain_check CHECK ((length(btrim(domain)) > 0)),
    CONSTRAINT audit_events_outcome_check CHECK ((outcome = ANY (ARRAY['succeeded'::text, 'denied'::text, 'failed'::text]))),
    CONSTRAINT audit_events_project_id_check CHECK (((project_id IS NULL) OR (length(btrim(project_id)) > 0))),
    CONSTRAINT audit_events_target_id_check CHECK (((target_id IS NULL) OR (length(btrim(target_id)) > 0))),
    CONSTRAINT audit_events_target_kind_check CHECK (((target_kind IS NULL) OR (length(btrim(target_kind)) > 0))),
    CONSTRAINT audit_events_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
WITH (fillfactor='100', autovacuum_vacuum_insert_scale_factor='0.05');
ALTER TABLE ONLY public.audit_events_p202702 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202702 ALTER COLUMN project_id SET STATISTICS 1000;
ALTER TABLE ONLY public.audit_events_p202702 ALTER COLUMN action SET STATISTICS 1000;


--
-- Name: billing_entries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.billing_entries (
    id uuid DEFAULT uuidv7() NOT NULL,
    charged_at timestamp with time zone NOT NULL,
    tenant_id text DEFAULT 'default'::text NOT NULL,
    attempt_id text NOT NULL,
    interaction_id text NOT NULL,
    run_id text NOT NULL,
    api_key_id text,
    project_id text,
    owner_user_id text,
    end_user_id text,
    billing_scope_kind smallint,
    billing_scope_id text,
    backend_kind text NOT NULL,
    provider_id text,
    worker_id text,
    route_id text NOT NULL,
    upstream_model text NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text NOT NULL,
    billing_custom_nanos bigint DEFAULT 0 NOT NULL,
    billing_usd_unconverted_nanos bigint DEFAULT 0 NOT NULL,
    CONSTRAINT billing_entries_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT billing_entries_billing_scope_id_check CHECK (((billing_scope_id IS NULL) OR (length(btrim(billing_scope_id)) > 0))),
    CONSTRAINT billing_entries_billing_scope_kind_check CHECK (((billing_scope_kind IS NULL) OR (billing_scope_kind = ANY (ARRAY[1, 2])))),
    CONSTRAINT billing_entries_check CHECK (((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))),
    CONSTRAINT billing_entries_end_user_id_check CHECK (((end_user_id IS NULL) OR (length(btrim(end_user_id)) > 0))),
    CONSTRAINT billing_entries_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
PARTITION BY RANGE (charged_at);
ALTER TABLE ONLY public.billing_entries ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries ALTER COLUMN api_key_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: billing_entries_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.billing_entries_p202612 (
    id uuid DEFAULT uuidv7() CONSTRAINT billing_entries_id_not_null NOT NULL,
    charged_at timestamp with time zone CONSTRAINT billing_entries_charged_at_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT billing_entries_tenant_id_not_null NOT NULL,
    attempt_id text CONSTRAINT billing_entries_attempt_id_not_null NOT NULL,
    interaction_id text CONSTRAINT billing_entries_interaction_id_not_null NOT NULL,
    run_id text CONSTRAINT billing_entries_run_id_not_null NOT NULL,
    api_key_id text,
    project_id text,
    owner_user_id text,
    end_user_id text,
    billing_scope_kind smallint,
    billing_scope_id text,
    backend_kind text CONSTRAINT billing_entries_backend_kind_not_null NOT NULL,
    provider_id text,
    worker_id text,
    route_id text CONSTRAINT billing_entries_route_id_not_null NOT NULL,
    upstream_model text CONSTRAINT billing_entries_upstream_model_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text CONSTRAINT billing_entries_billing_state_not_null NOT NULL,
    billing_custom_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_custom_nanos_not_null NOT NULL,
    billing_usd_unconverted_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_usd_unconverted_nanos_not_null NOT NULL,
    CONSTRAINT billing_entries_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT billing_entries_billing_scope_id_check CHECK (((billing_scope_id IS NULL) OR (length(btrim(billing_scope_id)) > 0))),
    CONSTRAINT billing_entries_billing_scope_kind_check CHECK (((billing_scope_kind IS NULL) OR (billing_scope_kind = ANY (ARRAY[1, 2])))),
    CONSTRAINT billing_entries_check CHECK (((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))),
    CONSTRAINT billing_entries_end_user_id_check CHECK (((end_user_id IS NULL) OR (length(btrim(end_user_id)) > 0))),
    CONSTRAINT billing_entries_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
);
ALTER TABLE ONLY public.billing_entries_p202612 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202612 ALTER COLUMN api_key_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202612 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: billing_entries_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.billing_entries_p202701 (
    id uuid DEFAULT uuidv7() CONSTRAINT billing_entries_id_not_null NOT NULL,
    charged_at timestamp with time zone CONSTRAINT billing_entries_charged_at_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT billing_entries_tenant_id_not_null NOT NULL,
    attempt_id text CONSTRAINT billing_entries_attempt_id_not_null NOT NULL,
    interaction_id text CONSTRAINT billing_entries_interaction_id_not_null NOT NULL,
    run_id text CONSTRAINT billing_entries_run_id_not_null NOT NULL,
    api_key_id text,
    project_id text,
    owner_user_id text,
    end_user_id text,
    billing_scope_kind smallint,
    billing_scope_id text,
    backend_kind text CONSTRAINT billing_entries_backend_kind_not_null NOT NULL,
    provider_id text,
    worker_id text,
    route_id text CONSTRAINT billing_entries_route_id_not_null NOT NULL,
    upstream_model text CONSTRAINT billing_entries_upstream_model_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text CONSTRAINT billing_entries_billing_state_not_null NOT NULL,
    billing_custom_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_custom_nanos_not_null NOT NULL,
    billing_usd_unconverted_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_usd_unconverted_nanos_not_null NOT NULL,
    CONSTRAINT billing_entries_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT billing_entries_billing_scope_id_check CHECK (((billing_scope_id IS NULL) OR (length(btrim(billing_scope_id)) > 0))),
    CONSTRAINT billing_entries_billing_scope_kind_check CHECK (((billing_scope_kind IS NULL) OR (billing_scope_kind = ANY (ARRAY[1, 2])))),
    CONSTRAINT billing_entries_check CHECK (((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))),
    CONSTRAINT billing_entries_end_user_id_check CHECK (((end_user_id IS NULL) OR (length(btrim(end_user_id)) > 0))),
    CONSTRAINT billing_entries_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
);
ALTER TABLE ONLY public.billing_entries_p202701 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202701 ALTER COLUMN api_key_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202701 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: billing_entries_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.billing_entries_p202702 (
    id uuid DEFAULT uuidv7() CONSTRAINT billing_entries_id_not_null NOT NULL,
    charged_at timestamp with time zone CONSTRAINT billing_entries_charged_at_not_null NOT NULL,
    tenant_id text DEFAULT 'default'::text CONSTRAINT billing_entries_tenant_id_not_null NOT NULL,
    attempt_id text CONSTRAINT billing_entries_attempt_id_not_null NOT NULL,
    interaction_id text CONSTRAINT billing_entries_interaction_id_not_null NOT NULL,
    run_id text CONSTRAINT billing_entries_run_id_not_null NOT NULL,
    api_key_id text,
    project_id text,
    owner_user_id text,
    end_user_id text,
    billing_scope_kind smallint,
    billing_scope_id text,
    backend_kind text CONSTRAINT billing_entries_backend_kind_not_null NOT NULL,
    provider_id text,
    worker_id text,
    route_id text CONSTRAINT billing_entries_route_id_not_null NOT NULL,
    upstream_model text CONSTRAINT billing_entries_upstream_model_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text CONSTRAINT billing_entries_billing_state_not_null NOT NULL,
    billing_custom_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_custom_nanos_not_null NOT NULL,
    billing_usd_unconverted_nanos bigint DEFAULT 0 CONSTRAINT billing_entries_billing_usd_unconverted_nanos_not_null NOT NULL,
    CONSTRAINT billing_entries_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT billing_entries_billing_scope_id_check CHECK (((billing_scope_id IS NULL) OR (length(btrim(billing_scope_id)) > 0))),
    CONSTRAINT billing_entries_billing_scope_kind_check CHECK (((billing_scope_kind IS NULL) OR (billing_scope_kind = ANY (ARRAY[1, 2])))),
    CONSTRAINT billing_entries_check CHECK (((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))),
    CONSTRAINT billing_entries_end_user_id_check CHECK (((end_user_id IS NULL) OR (length(btrim(end_user_id)) > 0))),
    CONSTRAINT billing_entries_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
);
ALTER TABLE ONLY public.billing_entries_p202702 ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202702 ALTER COLUMN api_key_id SET STATISTICS 1000;
ALTER TABLE ONLY public.billing_entries_p202702 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: cli_grants; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.cli_grants (
    id text NOT NULL,
    auth_mode text NOT NULL,
    user_id text NOT NULL,
    credential_revision bigint NOT NULL,
    default_project_id text NOT NULL,
    token_hash text NOT NULL,
    code_challenge text,
    redirect_uri text,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    refresh_hash text,
    issued_at timestamp with time zone,
    access_expires_at timestamp with time zone,
    CONSTRAINT cli_grants_check CHECK (((code_challenge IS NULL) = (redirect_uri IS NULL)))
);


--
-- Name: content_scopes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.content_scopes (
    id bigint NOT NULL,
    principal text NOT NULL
);


--
-- Name: content_scopes_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.content_scopes ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.content_scopes_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: contents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.contents (
    id bigint NOT NULL,
    scope_id bigint NOT NULL,
    digest bytea NOT NULL,
    format smallint NOT NULL,
    raw_len bigint NOT NULL,
    storage_kind smallint DEFAULT 0 NOT NULL,
    body bytea,
    external_key text,
    gc_candidate_at timestamp with time zone,
    CONSTRAINT contents_check CHECK ((((storage_kind = 0) AND (body IS NOT NULL) AND (external_key IS NULL)) OR ((storage_kind = 1) AND (body IS NULL) AND (external_key IS NOT NULL) AND (length(btrim(external_key)) > 0)))),
    CONSTRAINT contents_digest_check CHECK ((octet_length(digest) = 32)),
    CONSTRAINT contents_format_check CHECK ((format = ANY (ARRAY[0, 1]))),
    CONSTRAINT contents_raw_len_check CHECK ((raw_len >= 0)),
    CONSTRAINT contents_storage_kind_check CHECK ((storage_kind = ANY (ARRAY[0, 1])))
);
ALTER TABLE ONLY public.contents ALTER COLUMN body SET STORAGE EXTERNAL;


--
-- Name: contents_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.contents ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.contents_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: credential_custom_rules; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_custom_rules (
    id text NOT NULL,
    project_id text,
    name text NOT NULL,
    description text NOT NULL,
    enabled boolean NOT NULL,
    spec jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT credential_custom_rules_spec_check CHECK ((jsonb_typeof(spec) = 'object'::text))
);


--
-- Name: credential_mapping_reuses; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses (
    partition_day date NOT NULL,
    marker text NOT NULL,
    interaction_id text NOT NULL,
    run_id text,
    source_type text NOT NULL,
    tool_id text DEFAULT ''::text NOT NULL,
    latest_input boolean DEFAULT false NOT NULL,
    last_reused_at timestamp with time zone NOT NULL
)
PARTITION BY RANGE (partition_day);


--
-- Name: credential_mapping_reuses_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20261229 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20261230 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20261231 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270101 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270102 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270103 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270104 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270105 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: credential_mapping_reuses_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.credential_mapping_reuses_p20270106 (
    partition_day date CONSTRAINT credential_mapping_reuses_partition_day_not_null NOT NULL,
    marker text CONSTRAINT credential_mapping_reuses_marker_not_null NOT NULL,
    interaction_id text CONSTRAINT credential_mapping_reuses_interaction_id_not_null NOT NULL,
    run_id text,
    source_type text CONSTRAINT credential_mapping_reuses_source_type_not_null NOT NULL,
    tool_id text DEFAULT ''::text CONSTRAINT credential_mapping_reuses_tool_id_not_null NOT NULL,
    latest_input boolean DEFAULT false CONSTRAINT credential_mapping_reuses_latest_input_not_null NOT NULL,
    last_reused_at timestamp with time zone CONSTRAINT credential_mapping_reuses_last_reused_at_not_null NOT NULL
);


--
-- Name: ephemeral_auth_flows; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.ephemeral_auth_flows (
    id uuid DEFAULT uuidv7() NOT NULL,
    flow_kind text NOT NULL,
    lookup_key_hash text NOT NULL,
    user_code text,
    state text NOT NULL,
    payload_json jsonb NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT ephemeral_auth_flows_check CHECK (((flow_kind <> 'cli_device_flow'::text) OR (user_code IS NOT NULL))),
    CONSTRAINT ephemeral_auth_flows_flow_kind_check CHECK ((flow_kind = ANY (ARRAY['cli_step_up'::text, 'cli_device_flow'::text]))),
    CONSTRAINT ephemeral_auth_flows_payload_json_check CHECK ((jsonb_typeof(payload_json) = 'object'::text)),
    CONSTRAINT ephemeral_auth_flows_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'approved'::text, 'denied'::text, 'consumed'::text, 'expired'::text])))
);


--
-- Name: history_marker_contents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_marker_contents (
    reference text NOT NULL,
    ordinal bigint NOT NULL,
    content_id bigint NOT NULL,
    CONSTRAINT history_marker_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: history_markers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_markers (
    reference text NOT NULL,
    principal text NOT NULL,
    kind text NOT NULL,
    activity text NOT NULL,
    tool_id text,
    call_payload jsonb,
    execution_state text,
    execution_owner text,
    lease_expires_at timestamp with time zone,
    execution_deadline timestamp with time zone,
    published_at timestamp with time zone,
    pending_until timestamp with time zone,
    segment_payload bytea,
    gc_candidate_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT history_markers_check CHECK ((((kind = 'thinking'::text) AND (tool_id IS NULL) AND (call_payload IS NULL) AND (execution_state IS NULL) AND (segment_payload IS NOT NULL)) OR ((kind = 'platform'::text) AND (tool_id IS NOT NULL) AND (call_payload IS NOT NULL) AND (execution_state IS NOT NULL) AND (execution_deadline IS NOT NULL)))),
    CONSTRAINT history_markers_check1 CHECK (((published_at IS NULL) OR (pending_until IS NULL))),
    CONSTRAINT history_markers_execution_state_check CHECK (((execution_state IS NULL) OR (execution_state = ANY (ARRAY['pending'::text, 'running'::text, 'completed'::text, 'failed'::text, 'interrupted'::text])))),
    CONSTRAINT history_markers_kind_check CHECK ((kind = ANY (ARRAY['platform'::text, 'thinking'::text])))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');
ALTER TABLE ONLY public.history_markers ALTER COLUMN segment_payload SET STORAGE EXTERNAL;


--
-- Name: history_retention_watermarks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_retention_watermarks (
    name text NOT NULL,
    "position" bigint NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: history_search_interactions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions (
    partition_day date NOT NULL,
    interaction_id text NOT NULL,
    principal text NOT NULL,
    root_id text NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    last_event_sequence bigint DEFAULT 0 NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 NOT NULL,
    indexed_terminal boolean DEFAULT false NOT NULL,
    segment_count integer DEFAULT 0 NOT NULL,
    truncated boolean DEFAULT false NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
)
PARTITION BY RANGE (partition_day);


--
-- Name: history_search_interactions_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20261229 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20261230 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20261231 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270101 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270102 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270103 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270104 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270105 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_interactions_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_interactions_p20270106 (
    partition_day date CONSTRAINT history_search_interactions_partition_day_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_interactions_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_interactions_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_interactions_root_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_interactions_occurred_at_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT history_search_interactions_last_event_sequence_not_null NOT NULL,
    last_commit_xid xid8 DEFAULT '0'::xid8 CONSTRAINT history_search_interactions_last_commit_xid_not_null NOT NULL,
    indexed_terminal boolean DEFAULT false CONSTRAINT history_search_interactions_indexed_terminal_not_null NOT NULL,
    segment_count integer DEFAULT 0 CONSTRAINT history_search_interactions_segment_count_not_null NOT NULL,
    truncated boolean DEFAULT false CONSTRAINT history_search_interactions_truncated_not_null NOT NULL,
    merged_tokens tsvector DEFAULT ''::tsvector CONSTRAINT history_search_interactions_merged_tokens_not_null NOT NULL,
    CONSTRAINT history_search_interactions_segment_count_check CHECK ((segment_count >= 0))
);


--
-- Name: history_search_segments; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments (
    partition_day date NOT NULL,
    id bigint NOT NULL,
    interaction_id text NOT NULL,
    principal text NOT NULL,
    root_id text NOT NULL,
    event_sequence bigint NOT NULL,
    segment_ordinal bigint NOT NULL,
    role_weight integer NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    byte_start bigint NOT NULL,
    byte_end bigint NOT NULL,
    tokens tsvector NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
)
PARTITION BY RANGE (partition_day);


--
-- Name: history_search_segments_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.history_search_segments ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.history_search_segments_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: history_search_segments_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20261229 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20261230 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20261231 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270101 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270102 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270103 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270104 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270105 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: history_search_segments_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.history_search_segments_p20270106 (
    partition_day date CONSTRAINT history_search_segments_partition_day_not_null NOT NULL,
    id bigint CONSTRAINT history_search_segments_id_not_null NOT NULL,
    interaction_id text CONSTRAINT history_search_segments_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT history_search_segments_principal_not_null NOT NULL,
    root_id text CONSTRAINT history_search_segments_root_id_not_null NOT NULL,
    event_sequence bigint CONSTRAINT history_search_segments_event_sequence_not_null NOT NULL,
    segment_ordinal bigint CONSTRAINT history_search_segments_segment_ordinal_not_null NOT NULL,
    role_weight integer CONSTRAINT history_search_segments_role_weight_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT history_search_segments_occurred_at_not_null NOT NULL,
    byte_start bigint CONSTRAINT history_search_segments_byte_start_not_null NOT NULL,
    byte_end bigint CONSTRAINT history_search_segments_byte_end_not_null NOT NULL,
    tokens tsvector CONSTRAINT history_search_segments_tokens_not_null NOT NULL,
    CONSTRAINT history_search_segments_byte_start_check CHECK ((byte_start >= 0)),
    CONSTRAINT history_search_segments_check CHECK ((byte_end >= byte_start)),
    CONSTRAINT history_search_segments_segment_ordinal_check CHECK ((segment_ordinal >= 0))
);


--
-- Name: inference_run_observations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations (
    partition_day date NOT NULL,
    id text NOT NULL,
    interaction_id text NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text NOT NULL,
    route_id text NOT NULL,
    model_display_name text,
    status text NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false NOT NULL,
    background_active bigint DEFAULT 0 NOT NULL,
    debug_enabled boolean NOT NULL,
    client_output_committed boolean DEFAULT false NOT NULL,
    started_at timestamp with time zone NOT NULL,
    last_active_at timestamp with time zone NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
)
PARTITION BY RANGE (partition_day);


--
-- Name: inference_run_observations_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20261229 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20261230 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20261231 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270101 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270102 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270103 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270104 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270105 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: inference_run_observations_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.inference_run_observations_p20270106 (
    partition_day date CONSTRAINT inference_run_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT inference_run_observations_id_not_null NOT NULL,
    interaction_id text CONSTRAINT inference_run_observations_interaction_id_not_null NOT NULL,
    parent_run_id text,
    generation_node_id text,
    generation_parent_id text,
    ingress_protocol text CONSTRAINT inference_run_observations_ingress_protocol_not_null NOT NULL,
    route_id text CONSTRAINT inference_run_observations_route_id_not_null NOT NULL,
    model_display_name text,
    status text CONSTRAINT inference_run_observations_status_not_null NOT NULL,
    terminal_reason text,
    user_interrupted boolean DEFAULT false CONSTRAINT inference_run_observations_user_interrupted_not_null NOT NULL,
    background_active bigint DEFAULT 0 CONSTRAINT inference_run_observations_background_active_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT inference_run_observations_debug_enabled_not_null NOT NULL,
    client_output_committed boolean DEFAULT false CONSTRAINT inference_run_observations_client_output_committed_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT inference_run_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT inference_run_observations_last_active_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT inference_run_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    delivery_completed_at timestamp with time zone,
    rejected_before_target boolean DEFAULT false CONSTRAINT inference_run_observations_rejected_before_target_not_null NOT NULL,
    grouping_reason text,
    stats_rolled_up boolean DEFAULT false CONSTRAINT inference_run_observations_stats_rolled_up_not_null NOT NULL,
    parent_partition_day date,
    CONSTRAINT inference_run_observations_background_active_check CHECK ((background_active >= 0))
);


--
-- Name: instance_window_counts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.instance_window_counts (
    instance_id text NOT NULL,
    started_at timestamp with time zone NOT NULL,
    cumulative bigint NOT NULL,
    shard_id smallint DEFAULT 0 NOT NULL,
    CONSTRAINT instance_window_counts_cumulative_check CHECK ((cumulative > 0)),
    CONSTRAINT instance_window_counts_shard_id_check CHECK (((shard_id >= 0) AND (shard_id <= 31)))
)
WITH (fillfactor='80', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: instance_window_minute_buckets; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.instance_window_minute_buckets (
    instance_id text NOT NULL,
    bucket_minute timestamp with time zone NOT NULL,
    shard smallint NOT NULL,
    request_count bigint DEFAULT 0 NOT NULL,
    CONSTRAINT instance_window_minute_buckets_request_count_check CHECK ((request_count >= 0)),
    CONSTRAINT instance_window_minute_buckets_shard_check CHECK (((shard >= 0) AND (shard <= 31)))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: instance_window_shard_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.instance_window_shard_state (
    instance_id text NOT NULL,
    shard_id smallint NOT NULL,
    last_clock_at timestamp with time zone NOT NULL,
    CONSTRAINT instance_window_shard_state_instance_id_check CHECK ((length(btrim(instance_id)) > 0)),
    CONSTRAINT instance_window_shard_state_shard_id_check CHECK (((shard_id >= 0) AND (shard_id <= 31)))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: instance_window_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.instance_window_state (
    instance_id text NOT NULL,
    last_clock_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT instance_window_state_instance_id_check CHECK ((length(btrim(instance_id)) > 0))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: interaction_observations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations (
    partition_day date NOT NULL,
    id text NOT NULL,
    principal text NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text NOT NULL,
    root_run_id text NOT NULL,
    first_route_id text NOT NULL,
    first_model_display_name text,
    status text NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone NOT NULL,
    last_active_at timestamp with time zone NOT NULL,
    observation_gap boolean DEFAULT false NOT NULL,
    last_event_sequence bigint DEFAULT 0 NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
)
PARTITION BY RANGE (partition_day);
ALTER TABLE ONLY public.interaction_observations ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20261229 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20261229 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20261229 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20261230 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20261230 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20261230 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20261231 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20261231 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20261231 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270101 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270101 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270101 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270102 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270102 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270102 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270103 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270103 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270103 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270104 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270104 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270104 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270105 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270105 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270105 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: interaction_observations_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.interaction_observations_p20270106 (
    partition_day date CONSTRAINT interaction_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT interaction_observations_id_not_null NOT NULL,
    principal text CONSTRAINT interaction_observations_principal_not_null NOT NULL,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    cli_user_id text,
    generation_root_id text,
    parent_interaction_id text,
    root_id text CONSTRAINT interaction_observations_root_id_not_null NOT NULL,
    root_run_id text CONSTRAINT interaction_observations_root_run_id_not_null NOT NULL,
    first_route_id text CONSTRAINT interaction_observations_first_route_id_not_null NOT NULL,
    first_model_display_name text,
    status text CONSTRAINT interaction_observations_status_not_null NOT NULL,
    owner_replica_id text,
    started_at timestamp with time zone CONSTRAINT interaction_observations_started_at_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT interaction_observations_last_active_at_not_null NOT NULL,
    observation_gap boolean DEFAULT false CONSTRAINT interaction_observations_observation_gap_not_null NOT NULL,
    last_event_sequence bigint DEFAULT 0 CONSTRAINT interaction_observations_last_event_sequence_not_null NOT NULL,
    input_sequence bigint,
    api_key_owner_user_id text,
    tool_lineage_tip text
);
ALTER TABLE ONLY public.interaction_observations_p20270106 ALTER COLUMN principal SET STATISTICS 1000;
ALTER TABLE ONLY public.interaction_observations_p20270106 ALTER COLUMN project_id SET STATISTICS 1000;


--
-- Name: model_backends; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_backends (
    id text NOT NULL,
    model_id text NOT NULL,
    backend_kind text DEFAULT 'provider'::text NOT NULL,
    provider_id text,
    worker_id text,
    worker_engine_id text,
    model text NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    thinking_level_map jsonb DEFAULT '[{"level": "off", "source": "generated", "control": {"type": "hidden"}}, {"level": "minimal", "source": "generated", "control": {"type": "hidden"}}, {"level": "low", "source": "generated", "control": {"type": "hidden"}}, {"level": "medium", "source": "generated", "control": {"type": "hidden"}}, {"level": "high", "source": "generated", "control": {"type": "hidden"}}, {"level": "xhigh", "source": "generated", "control": {"type": "hidden"}}, {"level": "max", "source": "generated", "control": {"type": "hidden"}}]'::jsonb NOT NULL,
    first_token_timeout_ms bigint DEFAULT 120000 NOT NULL,
    target_retry_budget integer DEFAULT 5 NOT NULL,
    target_cooldown_ms bigint DEFAULT 120000 NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    config_mode text DEFAULT 'shared'::text NOT NULL,
    max_queue_wait_ms bigint,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT model_backends_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT model_backends_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (worker_id IS NULL) AND (worker_engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_engine_id IS NOT NULL) AND (length(btrim(worker_engine_id)) > 0)))),
    CONSTRAINT model_backends_config_mode_check CHECK ((config_mode = ANY (ARRAY['shared'::text, 'custom'::text]))),
    CONSTRAINT model_backends_first_token_timeout_ms_check CHECK ((first_token_timeout_ms >= 0)),
    CONSTRAINT model_backends_max_queue_wait_ms_check CHECK (((max_queue_wait_ms IS NULL) OR (max_queue_wait_ms >= 0))),
    CONSTRAINT model_backends_model_check CHECK ((btrim(model) <> ''::text)),
    CONSTRAINT model_backends_target_cooldown_ms_check CHECK ((target_cooldown_ms >= 0)),
    CONSTRAINT model_backends_target_retry_budget_check CHECK ((target_retry_budget >= 0)),
    CONSTRAINT model_backends_thinking_level_map_check CHECK ((jsonb_typeof(thinking_level_map) = 'array'::text))
);
ALTER TABLE ONLY public.model_backends ALTER COLUMN model_id SET STATISTICS 1000;
ALTER TABLE ONLY public.model_backends ALTER COLUMN provider_id SET STATISTICS 1000;


--
-- Name: model_changes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_changes (
    id text DEFAULT (uuidv7())::text NOT NULL,
    provider_id text NOT NULL,
    checked_at timestamp with time zone NOT NULL,
    source text NOT NULL,
    change_types text[] DEFAULT '{}'::text[] NOT NULL,
    search_text text DEFAULT ''::text NOT NULL,
    record_json jsonb NOT NULL,
    CONSTRAINT model_changes_record_json_check CHECK ((jsonb_typeof(record_json) = 'object'::text))
);


--
-- Name: model_rollups_15m; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_rollups_15m (
    filter_scope text NOT NULL,
    filter_id text NOT NULL,
    model_kind text NOT NULL,
    bucket_start timestamp with time zone NOT NULL,
    provider_id text NOT NULL,
    model_key text NOT NULL,
    label text NOT NULL,
    request_count bigint DEFAULT 0 NOT NULL,
    input_tokens_sum bigint DEFAULT 0 NOT NULL,
    input_tokens_known bigint DEFAULT 0 NOT NULL,
    output_tokens_sum bigint DEFAULT 0 NOT NULL,
    output_tokens_known bigint DEFAULT 0 NOT NULL,
    cache_read_tokens_sum bigint DEFAULT 0 NOT NULL,
    cache_read_tokens_known bigint DEFAULT 0 NOT NULL,
    cache_write_tokens_sum bigint DEFAULT 0 NOT NULL,
    cache_write_tokens_known bigint DEFAULT 0 NOT NULL
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: model_turn_observations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations (
    partition_day date NOT NULL,
    id text NOT NULL,
    run_id text NOT NULL,
    interaction_id text NOT NULL,
    route_id text NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text NOT NULL,
    started_at timestamp with time zone NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
)
PARTITION BY RANGE (partition_day);


--
-- Name: model_turn_observations_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20261229 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20261230 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20261231 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270101 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270102 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270103 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270104 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270105 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: model_turn_observations_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.model_turn_observations_p20270106 (
    partition_day date CONSTRAINT model_turn_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT model_turn_observations_id_not_null NOT NULL,
    run_id text CONSTRAINT model_turn_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT model_turn_observations_interaction_id_not_null NOT NULL,
    route_id text CONSTRAINT model_turn_observations_route_id_not_null NOT NULL,
    model_display_name text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text,
    route_purpose text,
    status text CONSTRAINT model_turn_observations_status_not_null NOT NULL,
    started_at timestamp with time zone CONSTRAINT model_turn_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    last_event_sequence bigint CONSTRAINT model_turn_observations_last_event_sequence_not_null NOT NULL,
    estimated_input_tokens bigint,
    CONSTRAINT model_turn_observations_estimated_input_tokens_check CHECK (((estimated_input_tokens IS NULL) OR (estimated_input_tokens >= 0))),
    CONSTRAINT model_turn_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: models; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.models (
    id text NOT NULL,
    model_id text NOT NULL,
    balance text DEFAULT 'traffic_equalization'::text NOT NULL,
    is_enabled boolean DEFAULT true NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    display_name text,
    default_thinking_level text,
    billing_json jsonb,
    purpose text,
    embedding_space_id text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT models_balance_check CHECK ((balance = ANY (ARRAY['traffic_equalization'::text, 'latency_preference'::text]))),
    CONSTRAINT models_billing_json_check CHECK (((billing_json IS NULL) OR (jsonb_typeof(billing_json) = 'object'::text))),
    CONSTRAINT models_check CHECK (((embedding_space_id IS NULL) OR (purpose = ANY (ARRAY['embedding'::text, 'rerank'::text])))),
    CONSTRAINT models_default_thinking_level_check CHECK (((default_thinking_level IS NULL) OR (default_thinking_level = ANY (ARRAY['off'::text, 'minimal'::text, 'low'::text, 'medium'::text, 'high'::text, 'xhigh'::text, 'max'::text])))),
    CONSTRAINT models_embedding_space_id_check CHECK (((embedding_space_id IS NULL) OR (length(btrim(embedding_space_id)) > 0))),
    CONSTRAINT models_purpose_check CHECK (((purpose IS NULL) OR (purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);


--
-- Name: native_compaction_sources; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.native_compaction_sources (
    record_id text NOT NULL,
    source_id text NOT NULL,
    CONSTRAINT native_compaction_sources_check CHECK ((record_id <> source_id))
);


--
-- Name: native_compaction_states; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.native_compaction_states (
    record_id text NOT NULL,
    principal text NOT NULL,
    native_identity text,
    fingerprint text NOT NULL,
    state_payload jsonb NOT NULL
);


--
-- Name: native_compactions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.native_compactions (
    id text NOT NULL,
    principal text NOT NULL,
    source_generation_id text,
    operation_id text NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    pending_until timestamp with time zone,
    confirmed_at timestamp with time zone,
    gc_candidate_at timestamp with time zone,
    atomic_checkpoint_id text,
    CONSTRAINT native_compactions_check CHECK (((confirmed_at IS NULL) OR (pending_until IS NULL)))
);


--
-- Name: observation_ephemeral_refs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs (
    partition_day date NOT NULL,
    principal text NOT NULL,
    ref_kind smallint NOT NULL,
    ref_key text NOT NULL,
    run_id text NOT NULL,
    interaction_id text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
)
PARTITION BY RANGE (partition_day);


--
-- Name: observation_ephemeral_refs_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20261229 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20261230 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20261231 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270101 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270102 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270103 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270104 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270105 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_ephemeral_refs_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_ephemeral_refs_p20270106 (
    partition_day date CONSTRAINT observation_ephemeral_refs_partition_day_not_null NOT NULL,
    principal text CONSTRAINT observation_ephemeral_refs_principal_not_null NOT NULL,
    ref_kind smallint CONSTRAINT observation_ephemeral_refs_ref_kind_not_null NOT NULL,
    ref_key text CONSTRAINT observation_ephemeral_refs_ref_key_not_null NOT NULL,
    run_id text CONSTRAINT observation_ephemeral_refs_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_ephemeral_refs_interaction_id_not_null NOT NULL,
    expires_at timestamp with time zone CONSTRAINT observation_ephemeral_refs_expires_at_not_null NOT NULL,
    CONSTRAINT observation_ephemeral_refs_ref_kind_check CHECK ((ref_kind = ANY (ARRAY[1, 2])))
);


--
-- Name: observation_event_contents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents (
    partition_day date NOT NULL,
    sequence bigint NOT NULL,
    ordinal bigint NOT NULL,
    content_id bigint NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
)
PARTITION BY RANGE (partition_day);


--
-- Name: observation_event_contents_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20261229 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20261230 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20261231 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270101 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270102 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270103 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270104 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270105 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_contents_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_contents_p20270106 (
    partition_day date CONSTRAINT observation_event_contents_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_event_contents_sequence_not_null NOT NULL,
    ordinal bigint CONSTRAINT observation_event_contents_ordinal_not_null NOT NULL,
    content_id bigint CONSTRAINT observation_event_contents_content_id_not_null NOT NULL,
    tool_id text,
    is_error boolean,
    CONSTRAINT observation_event_contents_check CHECK (((tool_id IS NULL) = (is_error IS NULL))),
    CONSTRAINT observation_event_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: observation_event_keys; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_event_keys (
    sequence bigint CONSTRAINT _stravia_event_keys_build_sequence_not_null NOT NULL,
    partition_day date CONSTRAINT _stravia_event_keys_build_partition_day_not_null NOT NULL
);


--
-- Name: observation_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events (
    partition_day date NOT NULL,
    sequence bigint NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
)
PARTITION BY RANGE (partition_day);
ALTER TABLE ONLY public.observation_events ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20261229 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20261229 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20261229 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20261230 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20261230 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20261230 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20261231 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20261231 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20261231 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270101 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270101 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270101 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270102 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270102 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270102 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270103 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270103 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270103 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270104 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270104 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270104 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270105 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270105 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270105 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_events_p20270106 (
    partition_day date CONSTRAINT observation_events_partition_day_not_null NOT NULL,
    sequence bigint CONSTRAINT observation_events_sequence_not_null NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() CONSTRAINT observation_events_commit_xid_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT observation_events_occurred_at_not_null NOT NULL,
    interaction_id text,
    run_id text,
    rejection_id text,
    kind text CONSTRAINT observation_events_kind_not_null NOT NULL,
    tool_id text,
    operation_id text,
    attrs bytea,
    model_turn_id text,
    attempt_id text,
    item_ordinal bigint,
    complete boolean,
    envelope bytea,
    CONSTRAINT observation_events_check CHECK ((((item_ordinal IS NULL) AND (complete IS NULL) AND (model_turn_id IS NULL) AND (attempt_id IS NULL) AND (envelope IS NULL)) OR ((item_ordinal IS NOT NULL) AND (item_ordinal >= 0) AND (complete IS NOT NULL) AND (interaction_id IS NOT NULL) AND (run_id IS NOT NULL) AND (kind = ANY (ARRAY['model_thinking'::text, 'client_visible_content'::text])))))
);
ALTER TABLE ONLY public.observation_events_p20270106 ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.observation_events_p20270106 ALTER COLUMN envelope SET STORAGE EXTERNAL;


--
-- Name: observation_events_sequence_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.observation_events ALTER COLUMN sequence ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.observation_events_sequence_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: observation_member_index; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_member_index (
    partition_day date CONSTRAINT _stravia_member_index_build_partition_day_not_null NOT NULL,
    id text CONSTRAINT _stravia_member_index_build_id_not_null NOT NULL,
    root_id text CONSTRAINT _stravia_member_index_build_root_id_not_null NOT NULL,
    project_id text,
    principal text CONSTRAINT _stravia_member_index_build_principal_not_null NOT NULL,
    last_active_at timestamp with time zone CONSTRAINT _stravia_member_index_build_last_active_at_not_null NOT NULL
);


--
-- Name: observation_tail_source_index; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_source_index (
    partition_day date CONSTRAINT _stravia_tail_source_build_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT _stravia_tail_source_build_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT _stravia_tail_source_build_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT _stravia_tail_source_build_principal_not_null NOT NULL,
    project_id text,
    last_unit_hash text CONSTRAINT _stravia_tail_source_build_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT _stravia_tail_source_build_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources (
    partition_day date NOT NULL,
    run_id text NOT NULL,
    interaction_id text NOT NULL,
    principal text NOT NULL,
    last_unit_hash text NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone NOT NULL
)
PARTITION BY RANGE (partition_day);


--
-- Name: observation_tail_sources_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20261229 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20261230 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20261231 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270101 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270102 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270103 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270104 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270105 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: observation_tail_sources_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.observation_tail_sources_p20270106 (
    partition_day date CONSTRAINT observation_tail_sources_partition_day_not_null NOT NULL,
    run_id text CONSTRAINT observation_tail_sources_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT observation_tail_sources_interaction_id_not_null NOT NULL,
    principal text CONSTRAINT observation_tail_sources_principal_not_null NOT NULL,
    last_unit_hash text CONSTRAINT observation_tail_sources_last_unit_hash_not_null NOT NULL,
    generation_node_id text,
    expires_at timestamp with time zone CONSTRAINT observation_tail_sources_expires_at_not_null NOT NULL
);


--
-- Name: project_models; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.project_models (
    project_id text NOT NULL,
    model_id text NOT NULL
);


--
-- Name: projects; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.projects (
    id text NOT NULL,
    tenant_id text DEFAULT 'default'::text NOT NULL,
    name text NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    is_default boolean DEFAULT false NOT NULL,
    is_enabled boolean DEFAULT true NOT NULL,
    rpm_limit integer,
    spend_limit_nanos bigint,
    allow_all_models boolean DEFAULT true NOT NULL,
    feature_overrides_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    icon text DEFAULT 'orbit'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT projects_feature_overrides_json_check CHECK ((jsonb_typeof(feature_overrides_json) = 'object'::text)),
    CONSTRAINT projects_icon_check CHECK (((icon = ANY (ARRAY['orbit'::text, 'folder'::text, 'box'::text, 'code'::text, 'rocket'::text, 'globe'::text, 'layers'::text, 'flask-conical'::text])) OR ((substr(icon, 1, 22) = 'data:image/png;base64,'::text) AND ((length(icon) >= 23) AND (length(icon) <= 32768))))),
    CONSTRAINT projects_rpm_limit_check CHECK (((rpm_limit IS NULL) OR (rpm_limit > 0))),
    CONSTRAINT projects_spend_limit_nanos_check CHECK (((spend_limit_nanos IS NULL) OR (spend_limit_nanos > 0))),
    CONSTRAINT projects_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0))
)
WITH (fillfactor='90', toast_tuple_target='128');
ALTER TABLE ONLY public.projects ALTER COLUMN tenant_id SET STATISTICS 1000;


--
-- Name: prompt_admission_epoch; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.prompt_admission_epoch (
    id smallint NOT NULL,
    epoch bigint NOT NULL,
    CONSTRAINT prompt_admission_epoch_id_check CHECK ((id = 1))
);


--
-- Name: prompt_admissions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.prompt_admissions (
    id text NOT NULL,
    principal text NOT NULL,
    parent_id text,
    atomic_lineage_created boolean DEFAULT false NOT NULL,
    ordinal bigint NOT NULL,
    user_turn_index bigint,
    dialogue_prompt_index bigint,
    history_count bigint NOT NULL,
    prefix_digest text NOT NULL,
    controls_digest text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    conversation_id text NOT NULL,
    conversation_created_at timestamp with time zone NOT NULL,
    user_prompt_id text,
    user_prompt_created_at timestamp with time zone,
    logical_turn_id text NOT NULL,
    logical_turn_created_at timestamp with time zone NOT NULL,
    context_window_id text,
    context_window_index bigint,
    CONSTRAINT prompt_admissions_check CHECK ((((ordinal = 0) AND (user_prompt_id IS NULL) AND (user_prompt_created_at IS NULL)) OR ((ordinal > 0) AND (user_prompt_id IS NOT NULL) AND (user_prompt_created_at IS NOT NULL)))),
    CONSTRAINT prompt_admissions_check1 CHECK (((ordinal = 0) OR ((logical_turn_id = user_prompt_id) AND (logical_turn_created_at = user_prompt_created_at)))),
    CONSTRAINT prompt_admissions_check2 CHECK (((context_window_id IS NULL) = (context_window_index IS NULL))),
    CONSTRAINT prompt_admissions_context_window_index_check CHECK (((context_window_index IS NULL) OR (context_window_index >= 0))),
    CONSTRAINT prompt_admissions_dialogue_prompt_index_check CHECK (((dialogue_prompt_index IS NULL) OR (dialogue_prompt_index >= 0))),
    CONSTRAINT prompt_admissions_history_count_check CHECK ((history_count >= 0)),
    CONSTRAINT prompt_admissions_ordinal_check CHECK ((ordinal >= 0)),
    CONSTRAINT prompt_admissions_user_turn_index_check CHECK (((user_turn_index IS NULL) OR (user_turn_index >= 0)))
);


--
-- Name: provider_account_holds; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_account_holds (
    provider_id text NOT NULL,
    held boolean NOT NULL,
    reason text,
    source_operation text,
    account_label text,
    action_url text,
    learn_more_url text,
    held_at timestamp with time zone,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    evidence_revision bigint DEFAULT 0 NOT NULL,
    evidence_oauth_connection_id text,
    evidence_at timestamp with time zone,
    cleared_at timestamp with time zone,
    CONSTRAINT provider_account_holds_check CHECK (((NOT held) OR (reason IS NOT NULL))),
    CONSTRAINT provider_account_holds_reason_check CHECK (((reason IS NULL) OR (reason = ANY (ARRAY['verification_required'::text, 'appeal_required'::text, 'account_suspended'::text]))))
);


--
-- Name: provider_allowance_latest; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_latest (
    provider_id text NOT NULL,
    account_identity text NOT NULL,
    snapshot jsonb NOT NULL,
    sampled_at timestamp with time zone NOT NULL,
    next_refresh_at timestamp with time zone NOT NULL,
    backoff_until timestamp with time zone,
    lease_owner text,
    lease_until timestamp with time zone,
    CONSTRAINT provider_allowance_latest_check CHECK (((lease_owner IS NULL) = (lease_until IS NULL)))
);


--
-- Name: provider_allowance_reset_baselines; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_reset_baselines (
    provider_id text NOT NULL,
    account_identity text NOT NULL,
    snapshot jsonb NOT NULL,
    remaining_value numeric,
    sampled_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT provider_allowance_reset_baselines_check CHECK ((expires_at > sampled_at))
);


--
-- Name: provider_allowance_reset_requests; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_reset_requests (
    provider_id text NOT NULL,
    request_id text NOT NULL,
    status text DEFAULT 'in_flight'::text NOT NULL,
    result jsonb,
    started_at timestamp with time zone DEFAULT now() NOT NULL,
    finished_at timestamp with time zone,
    CONSTRAINT provider_allowance_reset_requests_check CHECK (((status = 'in_flight'::text) = (finished_at IS NULL))),
    CONSTRAINT provider_allowance_reset_requests_check1 CHECK (((status = 'in_flight'::text) = (result IS NULL))),
    CONSTRAINT provider_allowance_reset_requests_request_id_check CHECK ((length(btrim(request_id)) > 0)),
    CONSTRAINT provider_allowance_reset_requests_status_check CHECK ((status = ANY (ARRAY['in_flight'::text, 'succeeded'::text, 'failed'::text])))
);


--
-- Name: provider_allowance_samples; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples (
    id text DEFAULT (uuidv7())::text NOT NULL,
    provider_id text NOT NULL,
    allowance_key text NOT NULL,
    sampled_at timestamp with time zone NOT NULL,
    used_value double precision,
    remaining_value double precision,
    limit_value double precision,
    used_percent double precision,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone
)
PARTITION BY RANGE (sampled_at);


--
-- Name: provider_allowance_samples_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_p202612 (
    id text DEFAULT (uuidv7())::text CONSTRAINT provider_allowance_samples_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_provider_id_not_null NOT NULL,
    allowance_key text CONSTRAINT provider_allowance_samples_allowance_key_not_null NOT NULL,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_sampled_at_not_null NOT NULL,
    used_value double precision,
    remaining_value double precision,
    limit_value double precision,
    used_percent double precision,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone
);


--
-- Name: provider_allowance_samples_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_p202701 (
    id text DEFAULT (uuidv7())::text CONSTRAINT provider_allowance_samples_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_provider_id_not_null NOT NULL,
    allowance_key text CONSTRAINT provider_allowance_samples_allowance_key_not_null NOT NULL,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_sampled_at_not_null NOT NULL,
    used_value double precision,
    remaining_value double precision,
    limit_value double precision,
    used_percent double precision,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone
);


--
-- Name: provider_allowance_samples_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_p202702 (
    id text DEFAULT (uuidv7())::text CONSTRAINT provider_allowance_samples_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_provider_id_not_null NOT NULL,
    allowance_key text CONSTRAINT provider_allowance_samples_allowance_key_not_null NOT NULL,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_sampled_at_not_null NOT NULL,
    used_value double precision,
    remaining_value double precision,
    limit_value double precision,
    used_percent double precision,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone
);


--
-- Name: provider_allowance_samples_v2; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_v2 (
    id uuid DEFAULT uuidv7() NOT NULL,
    provider_id text NOT NULL,
    account_identity text NOT NULL,
    model_id text,
    raw_item_key text NOT NULL,
    item_kind text NOT NULL,
    window_seconds bigint,
    pool_group text,
    condition text,
    item_state text NOT NULL,
    reset_mode text,
    event_kind text NOT NULL,
    used_value numeric,
    remaining_value numeric,
    limit_value numeric,
    used_percent numeric,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone,
    sampled_at timestamp with time zone NOT NULL,
    is_heartbeat boolean NOT NULL
)
PARTITION BY RANGE (sampled_at);


--
-- Name: provider_allowance_samples_v2_p202611; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_v2_p202611 (
    id uuid DEFAULT uuidv7() CONSTRAINT provider_allowance_samples_v2_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_v2_provider_id_not_null NOT NULL,
    account_identity text CONSTRAINT provider_allowance_samples_v2_account_identity_not_null NOT NULL,
    model_id text,
    raw_item_key text CONSTRAINT provider_allowance_samples_v2_raw_item_key_not_null NOT NULL,
    item_kind text CONSTRAINT provider_allowance_samples_v2_item_kind_not_null NOT NULL,
    window_seconds bigint,
    pool_group text,
    condition text,
    item_state text CONSTRAINT provider_allowance_samples_v2_item_state_not_null NOT NULL,
    reset_mode text,
    event_kind text CONSTRAINT provider_allowance_samples_v2_event_kind_not_null NOT NULL,
    used_value numeric,
    remaining_value numeric,
    limit_value numeric,
    used_percent numeric,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_v2_sampled_at_not_null NOT NULL,
    is_heartbeat boolean CONSTRAINT provider_allowance_samples_v2_is_heartbeat_not_null NOT NULL
);


--
-- Name: provider_allowance_samples_v2_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_v2_p202612 (
    id uuid DEFAULT uuidv7() CONSTRAINT provider_allowance_samples_v2_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_v2_provider_id_not_null NOT NULL,
    account_identity text CONSTRAINT provider_allowance_samples_v2_account_identity_not_null NOT NULL,
    model_id text,
    raw_item_key text CONSTRAINT provider_allowance_samples_v2_raw_item_key_not_null NOT NULL,
    item_kind text CONSTRAINT provider_allowance_samples_v2_item_kind_not_null NOT NULL,
    window_seconds bigint,
    pool_group text,
    condition text,
    item_state text CONSTRAINT provider_allowance_samples_v2_item_state_not_null NOT NULL,
    reset_mode text,
    event_kind text CONSTRAINT provider_allowance_samples_v2_event_kind_not_null NOT NULL,
    used_value numeric,
    remaining_value numeric,
    limit_value numeric,
    used_percent numeric,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_v2_sampled_at_not_null NOT NULL,
    is_heartbeat boolean CONSTRAINT provider_allowance_samples_v2_is_heartbeat_not_null NOT NULL
);


--
-- Name: provider_allowance_samples_v2_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_v2_p202701 (
    id uuid DEFAULT uuidv7() CONSTRAINT provider_allowance_samples_v2_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_v2_provider_id_not_null NOT NULL,
    account_identity text CONSTRAINT provider_allowance_samples_v2_account_identity_not_null NOT NULL,
    model_id text,
    raw_item_key text CONSTRAINT provider_allowance_samples_v2_raw_item_key_not_null NOT NULL,
    item_kind text CONSTRAINT provider_allowance_samples_v2_item_kind_not_null NOT NULL,
    window_seconds bigint,
    pool_group text,
    condition text,
    item_state text CONSTRAINT provider_allowance_samples_v2_item_state_not_null NOT NULL,
    reset_mode text,
    event_kind text CONSTRAINT provider_allowance_samples_v2_event_kind_not_null NOT NULL,
    used_value numeric,
    remaining_value numeric,
    limit_value numeric,
    used_percent numeric,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_v2_sampled_at_not_null NOT NULL,
    is_heartbeat boolean CONSTRAINT provider_allowance_samples_v2_is_heartbeat_not_null NOT NULL
);


--
-- Name: provider_allowance_samples_v2_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_samples_v2_p202702 (
    id uuid DEFAULT uuidv7() CONSTRAINT provider_allowance_samples_v2_id_not_null NOT NULL,
    provider_id text CONSTRAINT provider_allowance_samples_v2_provider_id_not_null NOT NULL,
    account_identity text CONSTRAINT provider_allowance_samples_v2_account_identity_not_null NOT NULL,
    model_id text,
    raw_item_key text CONSTRAINT provider_allowance_samples_v2_raw_item_key_not_null NOT NULL,
    item_kind text CONSTRAINT provider_allowance_samples_v2_item_kind_not_null NOT NULL,
    window_seconds bigint,
    pool_group text,
    condition text,
    item_state text CONSTRAINT provider_allowance_samples_v2_item_state_not_null NOT NULL,
    reset_mode text,
    event_kind text CONSTRAINT provider_allowance_samples_v2_event_kind_not_null NOT NULL,
    used_value numeric,
    remaining_value numeric,
    limit_value numeric,
    used_percent numeric,
    amount_unit text,
    currency text,
    reset_at timestamp with time zone,
    sampled_at timestamp with time zone CONSTRAINT provider_allowance_samples_v2_sampled_at_not_null NOT NULL,
    is_heartbeat boolean CONSTRAINT provider_allowance_samples_v2_is_heartbeat_not_null NOT NULL
);


--
-- Name: provider_allowance_suspensions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_allowance_suspensions (
    id bigint NOT NULL,
    provider_id text NOT NULL,
    model_id text,
    suspended boolean DEFAULT true NOT NULL,
    suspended_at timestamp with time zone,
    triggered_keys text[] DEFAULT '{}'::text[] NOT NULL,
    earliest_reset_at timestamp with time zone,
    until_at timestamp with time zone,
    evidence_at timestamp with time zone NOT NULL,
    effective_range tstzrange,
    CONSTRAINT provider_allowance_suspensions_check CHECK ((((model_id IS NULL) AND (until_at IS NULL) AND (((NOT suspended) AND (effective_range IS NULL)) OR (suspended AND (effective_range IS NOT NULL)))) OR ((model_id IS NOT NULL) AND (suspended = true) AND (until_at IS NOT NULL) AND (effective_range IS NOT NULL) AND (upper(effective_range) = until_at)))),
    CONSTRAINT provider_allowance_suspensions_effective_range_check CHECK (((effective_range IS NULL) OR ((NOT isempty(effective_range)) AND lower_inc(effective_range) AND (NOT upper_inc(effective_range)) AND (lower(effective_range) IS NOT NULL))))
);


--
-- Name: provider_allowance_suspensions_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.provider_allowance_suspensions ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.provider_allowance_suspensions_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: provider_cost_plans; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_cost_plans (
    id text NOT NULL,
    provider_id text NOT NULL,
    effective_from timestamp with time zone NOT NULL,
    effective_to timestamp with time zone,
    effective_range tstzrange GENERATED ALWAYS AS (tstzrange(effective_from, effective_to, '[)'::text)) STORED NOT NULL,
    basis text NOT NULL,
    period text,
    price_usd_nanos bigint,
    price_custom_nanos bigint,
    price_currency text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT provider_cost_plans_check CHECK (((effective_to IS NULL) OR (effective_to > effective_from)))
);


--
-- Name: provider_model_cost_rules; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_model_cost_rules (
    provider_id text NOT NULL,
    model_id text NOT NULL,
    rule_index integer NOT NULL,
    rule_kind text NOT NULL,
    threshold_tokens bigint NOT NULL,
    cost_input numeric,
    cost_output numeric,
    cost_cache_read numeric,
    cost_cache_write numeric,
    CONSTRAINT provider_model_cost_rules_cost_cache_read_check CHECK (((cost_cache_read IS NULL) OR (cost_cache_read >= (0)::numeric))),
    CONSTRAINT provider_model_cost_rules_cost_cache_write_check CHECK (((cost_cache_write IS NULL) OR (cost_cache_write >= (0)::numeric))),
    CONSTRAINT provider_model_cost_rules_cost_input_check CHECK (((cost_input IS NULL) OR (cost_input >= (0)::numeric))),
    CONSTRAINT provider_model_cost_rules_cost_output_check CHECK (((cost_output IS NULL) OR (cost_output >= (0)::numeric))),
    CONSTRAINT provider_model_cost_rules_rule_index_check CHECK ((rule_index >= 0)),
    CONSTRAINT provider_model_cost_rules_rule_kind_check CHECK ((rule_kind = ANY (ARRAY['context_over_200k'::text, 'tier'::text]))),
    CONSTRAINT provider_model_cost_rules_threshold_tokens_check CHECK ((threshold_tokens >= 0))
);


--
-- Name: provider_model_fingerprints; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_model_fingerprints (
    provider_id text NOT NULL,
    model_id text NOT NULL,
    target_mode text DEFAULT 'auto'::text NOT NULL,
    manual_target_id text,
    top_k integer DEFAULT 1 NOT NULL,
    min_confidence double precision DEFAULT 0 NOT NULL,
    reasoning_effort text DEFAULT 'low'::text NOT NULL,
    last_run_id text,
    last_checked_at timestamp with time zone,
    last_expected_target_id text,
    last_target_match_kind text,
    last_outcome text,
    last_inconclusive_reason text,
    last_top1_model_id text,
    last_top1_confidence double precision,
    last_scores_json jsonb,
    last_samples_json jsonb,
    last_bank_version text,
    last_bank_sha256 text,
    revision bigint DEFAULT 1 NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT provider_model_fingerprints_last_outcome_check CHECK ((last_outcome = ANY (ARRAY['passed'::text, 'mismatch'::text, 'inconclusive'::text]))),
    CONSTRAINT provider_model_fingerprints_last_target_match_kind_check CHECK ((last_target_match_kind = ANY (ARRAY['exact'::text, 'normalized'::text, 'manual'::text, 'unmatched'::text]))),
    CONSTRAINT provider_model_fingerprints_min_confidence_check CHECK (((min_confidence >= (0)::double precision) AND (min_confidence <= (1)::double precision))),
    CONSTRAINT provider_model_fingerprints_reasoning_effort_check CHECK ((reasoning_effort = ANY (ARRAY['off'::text, 'minimal'::text, 'low'::text, 'medium'::text, 'high'::text]))),
    CONSTRAINT provider_model_fingerprints_target_mode_check CHECK ((target_mode = ANY (ARRAY['auto'::text, 'manual'::text]))),
    CONSTRAINT provider_model_fingerprints_top_k_check CHECK (((top_k >= 1) AND (top_k <= 5)))
);


--
-- Name: provider_model_sync_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_model_sync_state (
    provider_id text NOT NULL,
    automatic_sync boolean DEFAULT true NOT NULL,
    has_successful_sync boolean DEFAULT false NOT NULL,
    last_check jsonb,
    CONSTRAINT provider_model_sync_state_last_check_check CHECK (((last_check IS NULL) OR (jsonb_typeof(last_check) = 'object'::text)))
);


--
-- Name: provider_models; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_models (
    provider_id text NOT NULL,
    model_id text NOT NULL,
    source_kind text NOT NULL,
    metadata_source_provider_id text,
    presence text NOT NULL,
    lifecycle_status text,
    selection_policy text DEFAULT 'auto'::text NOT NULL,
    name text,
    family text,
    open_weights boolean,
    limit_context bigint,
    cost_input numeric,
    cost_output numeric,
    cost_cache_read numeric,
    cost_cache_write numeric,
    metadata_json jsonb NOT NULL,
    source_metadata_json jsonb,
    snapshot_state jsonb DEFAULT '{"type": "edited", "source": null}'::jsonb NOT NULL,
    revision bigint DEFAULT 1 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT provider_models_cost_cache_read_check CHECK (((cost_cache_read IS NULL) OR (cost_cache_read >= (0)::numeric))),
    CONSTRAINT provider_models_cost_cache_write_check CHECK (((cost_cache_write IS NULL) OR (cost_cache_write >= (0)::numeric))),
    CONSTRAINT provider_models_cost_input_check CHECK (((cost_input IS NULL) OR (cost_input >= (0)::numeric))),
    CONSTRAINT provider_models_cost_output_check CHECK (((cost_output IS NULL) OR (cost_output >= (0)::numeric))),
    CONSTRAINT provider_models_lifecycle_status_check CHECK (((lifecycle_status IS NULL) OR (lifecycle_status = ANY (ARRAY['alpha'::text, 'beta'::text, 'deprecated'::text])))),
    CONSTRAINT provider_models_limit_context_check CHECK (((limit_context IS NULL) OR (limit_context >= 0))),
    CONSTRAINT provider_models_metadata_json_check CHECK ((jsonb_typeof(metadata_json) = 'object'::text)),
    CONSTRAINT provider_models_presence_check CHECK ((presence = ANY (ARRAY['present'::text, 'missing'::text]))),
    CONSTRAINT provider_models_revision_check CHECK ((revision > 0)),
    CONSTRAINT provider_models_selection_policy_check CHECK ((selection_policy = ANY (ARRAY['auto'::text, 'force_enabled'::text, 'force_disabled'::text]))),
    CONSTRAINT provider_models_snapshot_state_check CHECK (((jsonb_typeof(snapshot_state) = 'object'::text) AND
CASE (snapshot_state ->> 'type'::text)
    WHEN 'unregistered'::text THEN (NOT (snapshot_state ? 'source'::text))
    WHEN 'imported'::text THEN COALESCE(((jsonb_typeof((snapshot_state -> 'source'::text)) = 'object'::text) AND
    CASE ((snapshot_state -> 'source'::text) ->> 'type'::text)
        WHEN 'provider_catalog'::text THEN (jsonb_typeof(((snapshot_state -> 'source'::text) -> 'provider_id'::text)) = 'string'::text)
        WHEN 'canonical'::text THEN (jsonb_typeof(((snapshot_state -> 'source'::text) -> 'model_id'::text)) = 'string'::text)
        WHEN 'discovery'::text THEN true
        ELSE false
    END), false)
    WHEN 'edited'::text THEN (COALESCE(((snapshot_state -> 'source'::text) = 'null'::jsonb), false) OR COALESCE(((jsonb_typeof((snapshot_state -> 'source'::text)) = 'object'::text) AND
    CASE ((snapshot_state -> 'source'::text) ->> 'type'::text)
        WHEN 'provider_catalog'::text THEN (jsonb_typeof(((snapshot_state -> 'source'::text) -> 'provider_id'::text)) = 'string'::text)
        WHEN 'canonical'::text THEN (jsonb_typeof(((snapshot_state -> 'source'::text) -> 'model_id'::text)) = 'string'::text)
        WHEN 'discovery'::text THEN true
        ELSE false
    END), false))
    ELSE false
END)),
    CONSTRAINT provider_models_source_kind_check CHECK ((source_kind = ANY (ARRAY['discovered'::text, 'manual'::text]))),
    CONSTRAINT provider_models_source_metadata_json_check CHECK (((source_metadata_json IS NULL) OR (jsonb_typeof(source_metadata_json) = 'object'::text)))
)
WITH (fillfactor='85', toast_tuple_target='128');
ALTER TABLE ONLY public.provider_models ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.provider_models ALTER COLUMN model_id SET STATISTICS 1000;


--
-- Name: provider_oauth_credentials; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.provider_oauth_credentials (
    provider_id text NOT NULL,
    connection_id text NOT NULL,
    driver_key text DEFAULT ''::text NOT NULL,
    scheme text DEFAULT ''::text NOT NULL,
    access_token text DEFAULT ''::text NOT NULL,
    refresh_token text,
    expires_at timestamp with time zone,
    resource_url text,
    subject_id text,
    scopes jsonb DEFAULT '[]'::jsonb NOT NULL,
    meta jsonb DEFAULT '{}'::jsonb NOT NULL,
    status text DEFAULT 'connected'::text NOT NULL,
    status_version integer DEFAULT 0 NOT NULL,
    last_error text,
    last_refresh_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT provider_oauth_credentials_meta_check CHECK ((jsonb_typeof(meta) = 'object'::text)),
    CONSTRAINT provider_oauth_credentials_scopes_check CHECK ((jsonb_typeof(scopes) = 'array'::text))
);


--
-- Name: providers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.providers (
    id text NOT NULL,
    name text NOT NULL,
    vendor text,
    protocol text NOT NULL,
    base_url text NOT NULL,
    preset_key text,
    channel text,
    models_source text,
    static_models text,
    api_key text NOT NULL,
    auth_mode text DEFAULT 'apikey'::text NOT NULL,
    access_token text,
    refresh_token text,
    expires_at timestamp with time zone,
    last_test_success boolean,
    last_test_at timestamp with time zone,
    is_enabled boolean DEFAULT true NOT NULL,
    priority integer DEFAULT 0 NOT NULL,
    adapter_credentials jsonb DEFAULT '{}'::jsonb NOT NULL,
    vendor_options jsonb DEFAULT '{}'::jsonb NOT NULL,
    credential_status text DEFAULT 'ok'::text NOT NULL,
    credential_invalid_at timestamp with time zone,
    revision bigint DEFAULT 0 NOT NULL,
    proxy_mode text DEFAULT 'system'::text NOT NULL,
    guarded_allowance_keys text[] DEFAULT '{}'::text[] NOT NULL,
    vendor_recovery_kinds text[] DEFAULT '{}'::text[] NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT providers_adapter_credentials_check CHECK ((jsonb_typeof(adapter_credentials) = 'object'::text)),
    CONSTRAINT providers_auth_mode_check CHECK ((auth_mode = ANY (ARRAY['apikey'::text, 'oauth'::text]))),
    CONSTRAINT providers_credential_status_check CHECK ((credential_status = ANY (ARRAY['ok'::text, 'invalid'::text]))),
    CONSTRAINT providers_proxy_mode_check CHECK ((length(btrim(proxy_mode)) > 0)),
    CONSTRAINT providers_vendor_options_check CHECK ((jsonb_typeof(vendor_options) = 'object'::text)),
    CONSTRAINT providers_vendor_recovery_kinds_check CHECK ((vendor_recovery_kinds <@ ARRAY['options'::text, 'credentials'::text, 'models'::text]))
)
WITH (fillfactor='85', toast_tuple_target='128');


--
-- Name: public_tool_executions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.public_tool_executions (
    id text NOT NULL,
    marker_reference text NOT NULL,
    principal text NOT NULL,
    source_kind text NOT NULL,
    source_run_id text,
    owner_replica_id text NOT NULL,
    handed_off_at timestamp with time zone,
    expires_at timestamp with time zone,
    retention_ms bigint NOT NULL,
    terminal_at timestamp with time zone,
    retention_started_at timestamp with time zone,
    CONSTRAINT public_tool_executions_check CHECK ((((source_kind = 'mcp'::text) AND (source_run_id IS NULL)) OR ((source_kind = 'inference_run'::text) AND (source_run_id IS NOT NULL)))),
    CONSTRAINT public_tool_executions_retention_ms_check CHECK ((retention_ms >= 0)),
    CONSTRAINT public_tool_executions_source_kind_check CHECK ((source_kind = ANY (ARRAY['mcp'::text, 'inference_run'::text])))
);


--
-- Name: rejected_request_observations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations (
    partition_day date NOT NULL,
    id text NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text NOT NULL,
    path text NOT NULL,
    ingress_protocol text NOT NULL,
    stage text NOT NULL,
    code text NOT NULL,
    status_code bigint NOT NULL,
    debug_enabled boolean NOT NULL,
    last_event_sequence bigint NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
)
PARTITION BY RANGE (partition_day);


--
-- Name: rejected_request_observations_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20261229 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20261230 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20261231 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270101 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270102 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270103 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270104 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270105 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: rejected_request_observations_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.rejected_request_observations_p20270106 (
    partition_day date CONSTRAINT rejected_request_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT rejected_request_observations_id_not_null NOT NULL,
    occurred_at timestamp with time zone CONSTRAINT rejected_request_observations_occurred_at_not_null NOT NULL,
    started_at timestamp with time zone,
    duration_ms bigint,
    method text CONSTRAINT rejected_request_observations_method_not_null NOT NULL,
    path text CONSTRAINT rejected_request_observations_path_not_null NOT NULL,
    ingress_protocol text CONSTRAINT rejected_request_observations_ingress_protocol_not_null NOT NULL,
    stage text CONSTRAINT rejected_request_observations_stage_not_null NOT NULL,
    code text CONSTRAINT rejected_request_observations_code_not_null NOT NULL,
    status_code bigint CONSTRAINT rejected_request_observations_status_code_not_null NOT NULL,
    debug_enabled boolean CONSTRAINT rejected_request_observations_debug_enabled_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT rejected_request_observations_last_event_sequence_not_null NOT NULL,
    failure_json jsonb,
    request_model text,
    api_key_id text,
    api_key_name text,
    project_id text,
    project_name text
);


--
-- Name: replica_leases; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.replica_leases (
    replica_id text NOT NULL,
    role text NOT NULL,
    hostname text,
    internal_addr text,
    started_at timestamp with time zone DEFAULT now() NOT NULL,
    heartbeat_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    CONSTRAINT replica_leases_metadata_check CHECK ((jsonb_typeof(metadata) = 'object'::text)),
    CONSTRAINT replica_leases_replica_id_check CHECK ((length(btrim(replica_id)) > 0)),
    CONSTRAINT replica_leases_role_check CHECK ((role = ANY (ARRAY['gateway'::text, 'desktop'::text, 'worker_hub'::text])))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: reversible_redaction_mappings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.reversible_redaction_mappings (
    reference text NOT NULL,
    principal text NOT NULL,
    secret text NOT NULL,
    published_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    last_detected_at timestamp with time zone NOT NULL,
    rule_ids jsonb DEFAULT '[]'::jsonb NOT NULL,
    pending_until timestamp with time zone,
    gc_candidate_at timestamp with time zone,
    CONSTRAINT reversible_redaction_mappings_check CHECK (((published_at IS NULL) OR (pending_until IS NULL))),
    CONSTRAINT reversible_redaction_mappings_rule_ids_check CHECK ((jsonb_typeof(rule_ids) = 'array'::text))
);


--
-- Name: rpm_window_counters; Type: TABLE; Schema: public; Owner: -
--

CREATE UNLOGGED TABLE public.rpm_window_counters (
    scope smallint NOT NULL,
    subject_id text NOT NULL,
    window_start timestamp with time zone NOT NULL,
    request_count integer DEFAULT 0 NOT NULL,
    CONSTRAINT rpm_window_counters_request_count_check CHECK ((request_count >= 0)),
    CONSTRAINT rpm_window_counters_scope_check CHECK ((scope = ANY (ARRAY[1, 2, 3, 4, 5]))),
    CONSTRAINT rpm_window_counters_subject_id_check CHECK ((length(btrim(subject_id)) > 0))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.01', autovacuum_vacuum_threshold='50');


--
-- Name: settings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.settings (
    name text NOT NULL,
    value text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);


--
-- Name: spend_ledgers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.spend_ledgers (
    owner_kind smallint NOT NULL,
    owner_id text NOT NULL,
    spend_limit_nanos bigint,
    spent_custom_nanos bigint DEFAULT 0 NOT NULL,
    spent_usd_unconverted_nanos bigint DEFAULT 0 NOT NULL,
    reset_at timestamp with time zone,
    reset_policy jsonb,
    next_reset_at timestamp with time zone,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT spend_ledgers_check CHECK (((owner_kind = ANY (ARRAY[3, 4, 5])) OR (spend_limit_nanos IS NULL))),
    CONSTRAINT spend_ledgers_owner_id_check CHECK ((length(btrim(owner_id)) > 0)),
    CONSTRAINT spend_ledgers_owner_kind_check CHECK ((owner_kind = ANY (ARRAY[1, 2, 3, 4, 5]))),
    CONSTRAINT spend_ledgers_reset_policy_check CHECK (((reset_policy IS NULL) OR (jsonb_typeof(reset_policy) = 'object'::text))),
    CONSTRAINT spend_ledgers_spend_limit_nanos_check CHECK (((spend_limit_nanos IS NULL) OR (spend_limit_nanos > 0)))
)
WITH (fillfactor='75', autovacuum_vacuum_threshold='50', autovacuum_vacuum_scale_factor='0.01');


--
-- Name: stats_rollup_outbox; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.stats_rollup_outbox (
    id bigint NOT NULL,
    commit_xid xid8 DEFAULT pg_current_xact_id() NOT NULL,
    source_kind smallint NOT NULL,
    source_id text NOT NULL,
    bucket_start timestamp with time zone NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT stats_rollup_outbox_payload_check CHECK ((jsonb_typeof(payload) = 'object'::text)),
    CONSTRAINT stats_rollup_outbox_source_kind_check CHECK ((source_kind = ANY (ARRAY[1, 2, 3, 4])))
);


--
-- Name: stats_rollup_outbox_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.stats_rollup_outbox ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.stats_rollup_outbox_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: target_attempt_observations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations (
    partition_day date NOT NULL,
    id text NOT NULL,
    model_turn_id text NOT NULL,
    run_id text NOT NULL,
    interaction_id text NOT NULL,
    target_id text NOT NULL,
    backend_kind text DEFAULT 'provider'::text NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text NOT NULL,
    protocol text NOT NULL,
    route_purpose text,
    project_id text,
    status text NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false NOT NULL,
    last_event_sequence bigint NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
)
PARTITION BY RANGE (partition_day);
ALTER TABLE ONLY public.target_attempt_observations ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20261229; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20261229 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20261229 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20261229 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20261230; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20261230 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20261230 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20261230 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20261231; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20261231 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20261231 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20261231 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270101; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270101 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270101 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270101 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270102; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270102 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270102 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270102 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270103; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270103 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270103 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270103 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270104; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270104 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270104 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270104 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270105; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270105 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270105 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270105 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: target_attempt_observations_p20270106; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.target_attempt_observations_p20270106 (
    partition_day date CONSTRAINT target_attempt_observations_partition_day_not_null NOT NULL,
    id text CONSTRAINT target_attempt_observations_id_not_null NOT NULL,
    model_turn_id text CONSTRAINT target_attempt_observations_model_turn_id_not_null NOT NULL,
    run_id text CONSTRAINT target_attempt_observations_run_id_not_null NOT NULL,
    interaction_id text CONSTRAINT target_attempt_observations_interaction_id_not_null NOT NULL,
    target_id text CONSTRAINT target_attempt_observations_target_id_not_null NOT NULL,
    backend_kind text DEFAULT 'provider'::text CONSTRAINT target_attempt_observations_backend_kind_not_null NOT NULL,
    provider_id text,
    provider_name text,
    worker_id text,
    worker_name text,
    engine_id text,
    upstream_model text CONSTRAINT target_attempt_observations_upstream_model_not_null NOT NULL,
    protocol text CONSTRAINT target_attempt_observations_protocol_not_null NOT NULL,
    route_purpose text,
    project_id text,
    status text CONSTRAINT target_attempt_observations_status_not_null NOT NULL,
    status_code bigint,
    error_code text,
    error_source text,
    error_message text,
    upstream_error_code text,
    started_at timestamp with time zone CONSTRAINT target_attempt_observations_started_at_not_null NOT NULL,
    finished_at timestamp with time zone,
    duration_ms bigint,
    first_token_ms bigint,
    input_tokens bigint,
    output_tokens bigint,
    cache_read_tokens bigint,
    cache_write_tokens bigint,
    reasoning_tokens bigint,
    image_count bigint,
    input_characters bigint,
    audio_duration_ms bigint,
    usage_recorded boolean DEFAULT false CONSTRAINT target_attempt_observations_usage_recorded_not_null NOT NULL,
    last_event_sequence bigint CONSTRAINT target_attempt_observations_last_event_sequence_not_null NOT NULL,
    cost_basis text,
    cost_usd_nanos bigint,
    cost_custom_nanos bigint,
    billing_state text,
    billing_usd_nanos bigint,
    billing_custom_nanos bigint,
    CONSTRAINT target_attempt_observations_audio_duration_ms_check CHECK (((audio_duration_ms IS NULL) OR (audio_duration_ms >= 0))),
    CONSTRAINT target_attempt_observations_backend_kind_check CHECK ((backend_kind = ANY (ARRAY['provider'::text, 'worker'::text]))),
    CONSTRAINT target_attempt_observations_check CHECK ((((backend_kind = 'provider'::text) AND (provider_id IS NOT NULL) AND (provider_name IS NOT NULL) AND (worker_id IS NULL) AND (worker_name IS NULL) AND (engine_id IS NULL)) OR ((backend_kind = 'worker'::text) AND (provider_id IS NULL) AND (provider_name IS NULL) AND (worker_id IS NOT NULL) AND (length(btrim(worker_id)) > 0) AND (worker_name IS NOT NULL) AND (length(btrim(worker_name)) > 0) AND (engine_id IS NOT NULL) AND (length(btrim(engine_id)) > 0)))),
    CONSTRAINT target_attempt_observations_image_count_check CHECK (((image_count IS NULL) OR (image_count >= 0))),
    CONSTRAINT target_attempt_observations_input_characters_check CHECK (((input_characters IS NULL) OR (input_characters >= 0))),
    CONSTRAINT target_attempt_observations_route_purpose_check CHECK (((route_purpose IS NULL) OR (route_purpose = ANY (ARRAY['inference'::text, 'image_generation'::text, 'web_search'::text, 'audio_speech'::text, 'audio_transcription'::text, 'embedding'::text, 'rerank'::text]))))
);
ALTER TABLE ONLY public.target_attempt_observations_p20270106 ALTER COLUMN provider_id SET STATISTICS 1000;
ALTER TABLE ONLY public.target_attempt_observations_p20270106 ALTER COLUMN upstream_model SET STATISTICS 1000;


--
-- Name: tool_child_deliveries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.tool_child_deliveries (
    child_id text NOT NULL,
    marker_reference text NOT NULL,
    generation_id text NOT NULL
);


--
-- Name: turn_node_compactions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.turn_node_compactions (
    node_pk bigint NOT NULL,
    record_id text NOT NULL
);


--
-- Name: turn_node_contents; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.turn_node_contents (
    node_pk bigint NOT NULL,
    scope_id bigint NOT NULL,
    ordinal bigint NOT NULL,
    content_id bigint NOT NULL,
    CONSTRAINT turn_node_contents_ordinal_check CHECK ((ordinal >= 0))
);


--
-- Name: turn_node_markers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.turn_node_markers (
    node_pk bigint NOT NULL,
    reference text NOT NULL
);


--
-- Name: turn_node_redaction_mappings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.turn_node_redaction_mappings (
    node_pk bigint NOT NULL,
    reference text NOT NULL
);


--
-- Name: turn_nodes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.turn_nodes (
    node_pk bigint NOT NULL,
    id text NOT NULL,
    scope_id bigint NOT NULL,
    kind text NOT NULL,
    parent_pk bigint,
    payload_version bigint NOT NULL,
    payload bytea NOT NULL,
    deleting boolean DEFAULT false NOT NULL,
    gc_candidate_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    prefix_namespace text,
    prefix_fingerprint text,
    prefix_item_count bigint,
    prefix_completed_at timestamp with time zone,
    prefix_projection_version bigint,
    prefix_controls_fingerprint text,
    prefix_context_fingerprint text,
    atomic_checkpoint_principal text,
    atomic_checkpoint_id text,
    CONSTRAINT turn_nodes_check CHECK (((atomic_checkpoint_principal IS NULL) = (atomic_checkpoint_id IS NULL))),
    CONSTRAINT turn_nodes_kind_check CHECK ((kind = ANY (ARRAY['response'::text, 'agent'::text, 'web_search'::text]))),
    CONSTRAINT turn_nodes_payload_version_check CHECK ((payload_version > 0))
);
ALTER TABLE ONLY public.turn_nodes ALTER COLUMN payload SET STORAGE EXTERNAL;


--
-- Name: turn_nodes_node_pk_seq; Type: SEQUENCE; Schema: public; Owner: -
--

ALTER TABLE public.turn_nodes ALTER COLUMN node_pk ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.turn_nodes_node_pk_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);


--
-- Name: usage_rollups_15m; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.usage_rollups_15m (
    scope text NOT NULL,
    identity text NOT NULL,
    bucket_start timestamp with time zone NOT NULL,
    tenant_id text DEFAULT 'default'::text NOT NULL,
    entity_id text,
    owner_user_id text,
    end_user_id text,
    billing_scope_kind smallint,
    billing_scope_id text,
    label text NOT NULL,
    request_count bigint DEFAULT 0 NOT NULL,
    terminal_request_count bigint DEFAULT 0 NOT NULL,
    failed_request_count bigint DEFAULT 0 NOT NULL,
    recovered_request_count bigint DEFAULT 0 NOT NULL,
    recovery_known_request_count bigint DEFAULT 0 NOT NULL,
    upstream_request_count bigint DEFAULT 0 NOT NULL,
    upstream_error_count bigint DEFAULT 0 NOT NULL,
    input_tokens_sum bigint DEFAULT 0 NOT NULL,
    input_tokens_known bigint DEFAULT 0 NOT NULL,
    output_tokens_sum bigint DEFAULT 0 NOT NULL,
    output_tokens_known bigint DEFAULT 0 NOT NULL,
    total_tokens bigint GENERATED ALWAYS AS ((input_tokens_sum + output_tokens_sum)),
    cache_read_tokens_sum bigint DEFAULT 0 NOT NULL,
    cache_read_tokens_known bigint DEFAULT 0 NOT NULL,
    cache_write_tokens_sum bigint DEFAULT 0 NOT NULL,
    cache_write_tokens_known bigint DEFAULT 0 NOT NULL,
    reasoning_tokens_sum bigint DEFAULT 0 NOT NULL,
    reasoning_tokens_known bigint DEFAULT 0 NOT NULL,
    duration_ms_sum bigint DEFAULT 0 NOT NULL,
    duration_ms_count bigint DEFAULT 0 NOT NULL,
    first_token_ms_sum bigint DEFAULT 0 NOT NULL,
    first_token_ms_count bigint DEFAULT 0 NOT NULL,
    successful_attempt_count bigint DEFAULT 0 NOT NULL,
    successful_output_known_count bigint DEFAULT 0 NOT NULL,
    successful_duration_known_count bigint DEFAULT 0 NOT NULL,
    successful_output_sum bigint DEFAULT 0 NOT NULL,
    successful_duration_sum bigint DEFAULT 0 NOT NULL,
    last_used_at timestamp with time zone NOT NULL,
    cost_custom_nanos bigint DEFAULT 0 NOT NULL,
    cost_usd_unconverted_nanos bigint DEFAULT 0 NOT NULL,
    cost_known_count bigint DEFAULT 0 NOT NULL,
    cost_unknown_count bigint DEFAULT 0 NOT NULL,
    payg_cost_custom_nanos bigint DEFAULT 0 NOT NULL,
    payg_cost_usd_unconverted_nanos bigint DEFAULT 0 NOT NULL,
    payg_cost_known_count bigint DEFAULT 0 NOT NULL,
    payg_cost_unknown_count bigint DEFAULT 0 NOT NULL,
    billing_custom_nanos bigint DEFAULT 0 NOT NULL,
    billing_usd_unconverted_nanos bigint DEFAULT 0 NOT NULL,
    billing_charged_count bigint DEFAULT 0 NOT NULL,
    billing_unknown_count bigint DEFAULT 0 NOT NULL,
    image_count_sum bigint DEFAULT 0 NOT NULL,
    input_characters_sum bigint DEFAULT 0 NOT NULL,
    audio_duration_ms_sum bigint DEFAULT 0 NOT NULL,
    audio_duration_known_count bigint DEFAULT 0 NOT NULL,
    tps_excluded_attempt_count bigint DEFAULT 0 NOT NULL,
    CONSTRAINT usage_rollups_15m_billing_scope_id_check CHECK (((billing_scope_id IS NULL) OR (length(btrim(billing_scope_id)) > 0))),
    CONSTRAINT usage_rollups_15m_billing_scope_kind_check CHECK (((billing_scope_kind IS NULL) OR (billing_scope_kind = ANY (ARRAY[1, 2])))),
    CONSTRAINT usage_rollups_15m_check CHECK (((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))),
    CONSTRAINT usage_rollups_15m_end_user_id_check CHECK (((end_user_id IS NULL) OR (length(btrim(end_user_id)) > 0))),
    CONSTRAINT usage_rollups_15m_tenant_id_check CHECK ((length(btrim(tenant_id)) > 0)),
    CONSTRAINT usage_rollups_15m_tps_excluded_attempt_count_check CHECK ((tps_excluded_attempt_count >= 0))
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');
ALTER TABLE ONLY public.usage_rollups_15m ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE ONLY public.usage_rollups_15m ALTER COLUMN owner_user_id SET STATISTICS 1000;


--
-- Name: user_rpm_limits; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_rpm_limits (
    user_id text NOT NULL,
    rpm_limit integer,
    CONSTRAINT user_rpm_limits_rpm_limit_check CHECK (((rpm_limit IS NULL) OR (rpm_limit > 0)))
);


--
-- Name: vendor_atomic_boundary_facts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_boundary_facts (
    node_id text NOT NULL,
    principal text NOT NULL,
    vendor_id text NOT NULL,
    provider_id text NOT NULL,
    provider_fence bigint NOT NULL,
    previous_id text,
    boundary_id text NOT NULL,
    window_id text NOT NULL,
    owner_admission_id text NOT NULL,
    source_admission_id text NOT NULL,
    source_item_gap bigint NOT NULL,
    source_unit_gap bigint NOT NULL,
    prefix_hash bytea NOT NULL,
    controls_hash bytea NOT NULL
);


--
-- Name: vendor_atomic_cells; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_cells (
    vendor_id text NOT NULL,
    provider_id text NOT NULL,
    principal text NOT NULL,
    admission_id text NOT NULL,
    cell_key text NOT NULL,
    revision bigint NOT NULL,
    payload bytea,
    journal_head text
);


--
-- Name: vendor_atomic_checkpoint_cells; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_checkpoint_cells (
    principal text NOT NULL,
    checkpoint_id text NOT NULL,
    vendor_id text NOT NULL,
    provider_id text NOT NULL,
    cell_key text NOT NULL,
    revision bigint NOT NULL,
    payload bytea,
    journal_head text
);


--
-- Name: vendor_atomic_checkpoints; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_checkpoints (
    principal text NOT NULL,
    checkpoint_id text NOT NULL,
    admission_id text NOT NULL,
    lease_id text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    boundary_head text,
    model_turn_cursor text,
    fork_count bigint DEFAULT 0 NOT NULL
);


--
-- Name: vendor_atomic_journal_nodes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_journal_nodes (
    node_id text NOT NULL,
    principal text NOT NULL,
    vendor_id text NOT NULL,
    provider_id text NOT NULL,
    data_epoch bigint NOT NULL,
    previous_id text,
    content_id bigint NOT NULL,
    logical_size bigint NOT NULL,
    document_size bigint NOT NULL,
    CONSTRAINT vendor_atomic_journal_nodes_document_size_check CHECK ((document_size >= 0)),
    CONSTRAINT vendor_atomic_journal_nodes_logical_size_check CHECK ((logical_size >= 0))
);


--
-- Name: vendor_atomic_journal_pins; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_journal_pins (
    principal text NOT NULL,
    admission_id text NOT NULL,
    lease_id text NOT NULL,
    node_id text NOT NULL,
    staged_bytes bigint DEFAULT 0 NOT NULL,
    CONSTRAINT vendor_atomic_journal_pins_staged_bytes_check CHECK ((staged_bytes >= 0))
);


--
-- Name: vendor_atomic_leases; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_leases (
    principal text NOT NULL,
    admission_id text NOT NULL,
    lease_id text NOT NULL,
    expires_at timestamp with time zone NOT NULL
)
WITH (fillfactor='75', autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='50');


--
-- Name: vendor_atomic_lineages; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_lineages (
    principal text NOT NULL,
    admission_id text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    history_epoch bigint DEFAULT 0 NOT NULL,
    boundary_head text,
    model_turn_cursor text,
    branched boolean DEFAULT false NOT NULL
);


--
-- Name: vendor_atomic_provider_fences; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_atomic_provider_fences (
    provider_id text NOT NULL,
    generation bigint NOT NULL
);


--
-- Name: vendor_plugin_catalogs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_plugin_catalogs (
    source_id text NOT NULL,
    release_id text NOT NULL,
    catalog_json jsonb NOT NULL,
    CONSTRAINT vendor_plugin_catalogs_catalog_json_check CHECK ((jsonb_typeof(catalog_json) = 'object'::text))
);


--
-- Name: vendor_plugin_check_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.vendor_plugin_check_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
-- Name: vendor_plugin_seen_digests; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_plugin_seen_digests (
    source_id text NOT NULL,
    vendor_id text NOT NULL,
    version text NOT NULL,
    digest text NOT NULL,
    conflict boolean DEFAULT false NOT NULL
);


--
-- Name: vendor_plugin_sources; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_plugin_sources (
    id text NOT NULL,
    source_json jsonb NOT NULL,
    repository_id text NOT NULL,
    repository text NOT NULL,
    fingerprint text NOT NULL,
    trust_revision bigint NOT NULL,
    enabled boolean NOT NULL,
    check_generation bigint DEFAULT 0 NOT NULL,
    incomplete boolean DEFAULT false NOT NULL,
    CONSTRAINT vendor_plugin_sources_source_json_check CHECK ((jsonb_typeof(source_json) = 'object'::text))
);


--
-- Name: vendor_plugins; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_plugins (
    vendor_id text NOT NULL,
    version text NOT NULL,
    source text NOT NULL,
    descriptor jsonb NOT NULL,
    digest text NOT NULL,
    revision bigint NOT NULL,
    data_epoch bigint NOT NULL,
    installed_at timestamp with time zone NOT NULL,
    origin text,
    CONSTRAINT vendor_plugins_data_epoch_check CHECK ((data_epoch >= 0)),
    CONSTRAINT vendor_plugins_descriptor_check CHECK ((jsonb_typeof(descriptor) = 'object'::text)),
    CONSTRAINT vendor_plugins_revision_check CHECK ((revision > 0)),
    CONSTRAINT vendor_plugins_source_check CHECK ((source = ANY (ARRAY['builtin'::text, 'local'::text, 'marketplace'::text])))
);


--
-- Name: vendor_private_state; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.vendor_private_state (
    provider_id text NOT NULL,
    vendor_id text NOT NULL,
    format_version text NOT NULL,
    payload bytea NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT vendor_private_state_payload_check CHECK ((octet_length(payload) <= 262144))
);


--
-- Name: web_providers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.web_providers (
    id text NOT NULL,
    name text NOT NULL,
    kind text NOT NULL,
    api_key text,
    last_test_success boolean,
    last_test_at timestamp with time zone,
    config_json jsonb,
    proxy_mode text DEFAULT 'system'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT web_providers_api_key_check CHECK (((api_key IS NULL) OR (length(btrim(api_key)) > 0))),
    CONSTRAINT web_providers_config_json_check CHECK (((config_json IS NULL) OR (jsonb_typeof(config_json) = 'object'::text))),
    CONSTRAINT web_providers_kind_check CHECK ((length(btrim(kind)) > 0)),
    CONSTRAINT web_providers_proxy_mode_check CHECK ((length(btrim(proxy_mode)) > 0))
);


--
-- Name: worker_credentials; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_credentials (
    key_id text NOT NULL,
    worker_id text NOT NULL,
    secret_hash text NOT NULL,
    status text NOT NULL,
    expires_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone,
    CONSTRAINT worker_credentials_check CHECK (((status <> 'retiring'::text) OR (expires_at IS NOT NULL))),
    CONSTRAINT worker_credentials_key_id_check CHECK ((length(btrim(key_id)) > 0)),
    CONSTRAINT worker_credentials_secret_hash_check CHECK ((length(btrim(secret_hash)) > 0)),
    CONSTRAINT worker_credentials_status_check CHECK ((status = ANY (ARRAY['active'::text, 'retiring'::text, 'revoked'::text])))
);


--
-- Name: worker_engine_spec_caches; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_engine_spec_caches (
    engine_id text NOT NULL,
    engine_tag text NOT NULL,
    specs_json jsonb NOT NULL,
    licenses_json jsonb NOT NULL,
    etag text,
    source_kind text NOT NULL,
    fetched_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_engine_spec_caches_engine_id_check CHECK ((length(btrim(engine_id)) > 0)),
    CONSTRAINT worker_engine_spec_caches_engine_tag_check CHECK ((length(btrim(engine_tag)) > 0)),
    CONSTRAINT worker_engine_spec_caches_etag_check CHECK (((etag IS NULL) OR (length(btrim(etag)) > 0))),
    CONSTRAINT worker_engine_spec_caches_licenses_json_check CHECK ((jsonb_typeof(licenses_json) = ANY (ARRAY['object'::text, 'array'::text]))),
    CONSTRAINT worker_engine_spec_caches_source_kind_check CHECK ((source_kind = ANY (ARRAY['github_upstream'::text, 'stravia_updater'::text, 'local_import'::text]))),
    CONSTRAINT worker_engine_spec_caches_specs_json_check CHECK ((jsonb_typeof(specs_json) = ANY (ARRAY['object'::text, 'array'::text])))
);


--
-- Name: worker_enrollment_tokens; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_enrollment_tokens (
    token_hash text NOT NULL,
    worker_id text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    consumed_at timestamp with time zone,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_enrollment_tokens_check CHECK (((consumed_at IS NULL) OR (revoked_at IS NULL))),
    CONSTRAINT worker_enrollment_tokens_token_hash_check CHECK ((length(btrim(token_hash)) > 0))
);


--
-- Name: worker_model_download_jobs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_model_download_jobs (
    id text NOT NULL,
    worker_id text NOT NULL,
    engine_id text NOT NULL,
    worker_model_id text NOT NULL,
    status text NOT NULL,
    stage text,
    request_spec_json jsonb NOT NULL,
    total_bytes bigint DEFAULT 0 NOT NULL,
    downloaded_bytes bigint DEFAULT 0 NOT NULL,
    progress_permille integer GENERATED ALWAYS AS (
CASE
    WHEN (total_bytes > 0) THEN LEAST(1000, (((downloaded_bytes * 1000) / total_bytes))::integer)
    ELSE 0
END),
    selected_mirror text,
    retry_count integer DEFAULT 0 NOT NULL,
    error_code text,
    error_message text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    finished_at timestamp with time zone,
    CONSTRAINT worker_model_download_jobs_downloaded_bytes_check CHECK ((downloaded_bytes >= 0)),
    CONSTRAINT worker_model_download_jobs_engine_id_check CHECK ((length(btrim(engine_id)) > 0)),
    CONSTRAINT worker_model_download_jobs_error_code_check CHECK (((error_code IS NULL) OR (length(btrim(error_code)) > 0))),
    CONSTRAINT worker_model_download_jobs_id_check CHECK ((length(btrim(id)) > 0)),
    CONSTRAINT worker_model_download_jobs_request_spec_json_check CHECK ((jsonb_typeof(request_spec_json) = 'object'::text)),
    CONSTRAINT worker_model_download_jobs_retry_count_check CHECK ((retry_count >= 0)),
    CONSTRAINT worker_model_download_jobs_selected_mirror_check CHECK (((selected_mirror IS NULL) OR (length(btrim(selected_mirror)) > 0))),
    CONSTRAINT worker_model_download_jobs_stage_check CHECK (((stage IS NULL) OR (stage = ANY (ARRAY['preflight'::text, 'probing_mirrors'::text, 'downloading'::text, 'verifying'::text, 'committing'::text])))),
    CONSTRAINT worker_model_download_jobs_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'running'::text, 'paused'::text, 'completed'::text, 'failed'::text, 'cancelled'::text]))),
    CONSTRAINT worker_model_download_jobs_total_bytes_check CHECK ((total_bytes >= 0)),
    CONSTRAINT worker_model_download_jobs_worker_model_id_check CHECK ((length(btrim(worker_model_id)) > 0))
);


--
-- Name: worker_model_license_acceptances; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_model_license_acceptances (
    model_source_key text NOT NULL,
    license_id text NOT NULL,
    accepted_by text NOT NULL,
    accepted_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_model_license_acceptances_accepted_by_check CHECK ((length(btrim(accepted_by)) > 0)),
    CONSTRAINT worker_model_license_acceptances_license_id_check CHECK ((length(btrim(license_id)) > 0)),
    CONSTRAINT worker_model_license_acceptances_model_source_key_check CHECK ((length(btrim(model_source_key)) > 0))
);


--
-- Name: worker_models; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_models (
    worker_id text NOT NULL,
    engine_id text NOT NULL,
    model_id text NOT NULL,
    install_state text NOT NULL,
    capabilities_json jsonb NOT NULL,
    source_meta_json jsonb NOT NULL,
    disk_bytes bigint DEFAULT 0 NOT NULL,
    last_reported_at timestamp with time zone NOT NULL,
    selection_policy text DEFAULT 'auto'::text NOT NULL,
    display_name text,
    defaults_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    cost_config_json jsonb,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_models_capabilities_json_check CHECK ((jsonb_typeof(capabilities_json) = 'object'::text)),
    CONSTRAINT worker_models_cost_config_json_check CHECK (((cost_config_json IS NULL) OR (jsonb_typeof(cost_config_json) = 'object'::text))),
    CONSTRAINT worker_models_defaults_json_check CHECK ((jsonb_typeof(defaults_json) = 'object'::text)),
    CONSTRAINT worker_models_disk_bytes_check CHECK ((disk_bytes >= 0)),
    CONSTRAINT worker_models_display_name_check CHECK (((display_name IS NULL) OR (length(btrim(display_name)) > 0))),
    CONSTRAINT worker_models_engine_id_check CHECK ((length(btrim(engine_id)) > 0)),
    CONSTRAINT worker_models_install_state_check CHECK ((install_state = ANY (ARRAY['ready'::text, 'unavailable'::text]))),
    CONSTRAINT worker_models_model_id_check CHECK ((length(btrim(model_id)) > 0)),
    CONSTRAINT worker_models_selection_policy_check CHECK ((selection_policy = ANY (ARRAY['auto'::text, 'force_disabled'::text]))),
    CONSTRAINT worker_models_source_meta_json_check CHECK ((jsonb_typeof(source_meta_json) = 'object'::text))
);


--
-- Name: worker_replica_routes; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_replica_routes (
    worker_id text NOT NULL,
    replica_id text NOT NULL,
    internal_addr text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_replica_routes_internal_addr_check CHECK ((length(btrim(internal_addr)) > 0))
);


--
-- Name: worker_telemetry_buckets; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_buckets (
    worker_id text NOT NULL,
    bucket_start timestamp with time zone NOT NULL,
    sample_count bigint NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 NOT NULL,
    ram_total_bytes bigint,
    ram_used_bytes_sum bigint,
    ram_used_bytes_max bigint,
    ram_sample_count bigint DEFAULT 0 NOT NULL,
    cpu_utilization_percent_sum double precision,
    cpu_utilization_percent_max double precision,
    cpu_utilization_sample_count bigint DEFAULT 0 NOT NULL,
    disk_total_bytes bigint,
    disk_available_bytes_min bigint,
    slots_total_max bigint DEFAULT 0 NOT NULL,
    slots_used_sum bigint DEFAULT 0 NOT NULL,
    slots_used_max bigint DEFAULT 0 NOT NULL,
    active_tasks_sum bigint DEFAULT 0 NOT NULL,
    active_tasks_max bigint DEFAULT 0 NOT NULL,
    queued_tasks_sum bigint DEFAULT 0 NOT NULL,
    queued_tasks_max bigint DEFAULT 0 NOT NULL,
    active_downloads_max bigint DEFAULT 0 NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_telemetry_buckets_active_downloads_max_check CHECK ((active_downloads_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_max_check CHECK ((active_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_sum_check CHECK ((active_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check3 CHECK ((((ram_sample_count = 0) AND (ram_used_bytes_sum IS NULL) AND (ram_used_bytes_max IS NULL)) OR ((ram_sample_count > 0) AND (ram_used_bytes_sum IS NOT NULL) AND (ram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check4 CHECK ((((cpu_utilization_sample_count = 0) AND (cpu_utilization_percent_sum IS NULL) AND (cpu_utilization_percent_max IS NULL)) OR ((cpu_utilization_sample_count > 0) AND (cpu_utilization_percent_sum IS NOT NULL) AND (cpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_max_check CHECK (((cpu_utilization_percent_max IS NULL) OR ((cpu_utilization_percent_max >= (0)::double precision) AND (cpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_sum_check CHECK (((cpu_utilization_percent_sum IS NULL) OR (cpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_check CHECK ((cpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_disk_available_bytes_min_check CHECK (((disk_available_bytes_min IS NULL) OR (disk_available_bytes_min >= 0))),
    CONSTRAINT worker_telemetry_buckets_disk_total_bytes_check CHECK (((disk_total_bytes IS NULL) OR (disk_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_max_check CHECK ((queued_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_check CHECK ((queued_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_sample_count_check CHECK ((ram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_total_bytes_check CHECK (((ram_total_bytes IS NULL) OR (ram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_max_check CHECK (((ram_used_bytes_max IS NULL) OR (ram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_sum_check CHECK (((ram_used_bytes_sum IS NULL) OR (ram_used_bytes_sum >= 0))),
    CONSTRAINT worker_telemetry_buckets_sample_count_check CHECK ((sample_count > 0)),
    CONSTRAINT worker_telemetry_buckets_slots_total_max_check CHECK ((slots_total_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_max_check CHECK ((slots_used_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_sum_check CHECK ((slots_used_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
)
PARTITION BY RANGE (bucket_start);


--
-- Name: worker_telemetry_buckets_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_buckets_p202612 (
    worker_id text CONSTRAINT worker_telemetry_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_buckets_bucket_start_not_null NOT NULL,
    sample_count bigint CONSTRAINT worker_telemetry_buckets_sample_count_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_not_null NOT NULL,
    ram_total_bytes bigint,
    ram_used_bytes_sum bigint,
    ram_used_bytes_max bigint,
    ram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_ram_sample_count_not_null NOT NULL,
    cpu_utilization_percent_sum double precision,
    cpu_utilization_percent_max double precision,
    cpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_not_null NOT NULL,
    disk_total_bytes bigint,
    disk_available_bytes_min bigint,
    slots_total_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_total_max_not_null NOT NULL,
    slots_used_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_sum_not_null NOT NULL,
    slots_used_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_max_not_null NOT NULL,
    active_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_sum_not_null NOT NULL,
    active_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_max_not_null NOT NULL,
    queued_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_not_null NOT NULL,
    queued_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_max_not_null NOT NULL,
    active_downloads_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_downloads_max_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_buckets_active_downloads_max_check CHECK ((active_downloads_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_max_check CHECK ((active_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_sum_check CHECK ((active_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check3 CHECK ((((ram_sample_count = 0) AND (ram_used_bytes_sum IS NULL) AND (ram_used_bytes_max IS NULL)) OR ((ram_sample_count > 0) AND (ram_used_bytes_sum IS NOT NULL) AND (ram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check4 CHECK ((((cpu_utilization_sample_count = 0) AND (cpu_utilization_percent_sum IS NULL) AND (cpu_utilization_percent_max IS NULL)) OR ((cpu_utilization_sample_count > 0) AND (cpu_utilization_percent_sum IS NOT NULL) AND (cpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_max_check CHECK (((cpu_utilization_percent_max IS NULL) OR ((cpu_utilization_percent_max >= (0)::double precision) AND (cpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_sum_check CHECK (((cpu_utilization_percent_sum IS NULL) OR (cpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_check CHECK ((cpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_disk_available_bytes_min_check CHECK (((disk_available_bytes_min IS NULL) OR (disk_available_bytes_min >= 0))),
    CONSTRAINT worker_telemetry_buckets_disk_total_bytes_check CHECK (((disk_total_bytes IS NULL) OR (disk_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_max_check CHECK ((queued_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_check CHECK ((queued_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_sample_count_check CHECK ((ram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_total_bytes_check CHECK (((ram_total_bytes IS NULL) OR (ram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_max_check CHECK (((ram_used_bytes_max IS NULL) OR (ram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_sum_check CHECK (((ram_used_bytes_sum IS NULL) OR (ram_used_bytes_sum >= 0))),
    CONSTRAINT worker_telemetry_buckets_sample_count_check CHECK ((sample_count > 0)),
    CONSTRAINT worker_telemetry_buckets_slots_total_max_check CHECK ((slots_total_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_max_check CHECK ((slots_used_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_sum_check CHECK ((slots_used_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_telemetry_buckets_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_buckets_p202701 (
    worker_id text CONSTRAINT worker_telemetry_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_buckets_bucket_start_not_null NOT NULL,
    sample_count bigint CONSTRAINT worker_telemetry_buckets_sample_count_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_not_null NOT NULL,
    ram_total_bytes bigint,
    ram_used_bytes_sum bigint,
    ram_used_bytes_max bigint,
    ram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_ram_sample_count_not_null NOT NULL,
    cpu_utilization_percent_sum double precision,
    cpu_utilization_percent_max double precision,
    cpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_not_null NOT NULL,
    disk_total_bytes bigint,
    disk_available_bytes_min bigint,
    slots_total_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_total_max_not_null NOT NULL,
    slots_used_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_sum_not_null NOT NULL,
    slots_used_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_max_not_null NOT NULL,
    active_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_sum_not_null NOT NULL,
    active_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_max_not_null NOT NULL,
    queued_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_not_null NOT NULL,
    queued_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_max_not_null NOT NULL,
    active_downloads_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_downloads_max_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_buckets_active_downloads_max_check CHECK ((active_downloads_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_max_check CHECK ((active_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_sum_check CHECK ((active_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check3 CHECK ((((ram_sample_count = 0) AND (ram_used_bytes_sum IS NULL) AND (ram_used_bytes_max IS NULL)) OR ((ram_sample_count > 0) AND (ram_used_bytes_sum IS NOT NULL) AND (ram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check4 CHECK ((((cpu_utilization_sample_count = 0) AND (cpu_utilization_percent_sum IS NULL) AND (cpu_utilization_percent_max IS NULL)) OR ((cpu_utilization_sample_count > 0) AND (cpu_utilization_percent_sum IS NOT NULL) AND (cpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_max_check CHECK (((cpu_utilization_percent_max IS NULL) OR ((cpu_utilization_percent_max >= (0)::double precision) AND (cpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_sum_check CHECK (((cpu_utilization_percent_sum IS NULL) OR (cpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_check CHECK ((cpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_disk_available_bytes_min_check CHECK (((disk_available_bytes_min IS NULL) OR (disk_available_bytes_min >= 0))),
    CONSTRAINT worker_telemetry_buckets_disk_total_bytes_check CHECK (((disk_total_bytes IS NULL) OR (disk_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_max_check CHECK ((queued_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_check CHECK ((queued_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_sample_count_check CHECK ((ram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_total_bytes_check CHECK (((ram_total_bytes IS NULL) OR (ram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_max_check CHECK (((ram_used_bytes_max IS NULL) OR (ram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_sum_check CHECK (((ram_used_bytes_sum IS NULL) OR (ram_used_bytes_sum >= 0))),
    CONSTRAINT worker_telemetry_buckets_sample_count_check CHECK ((sample_count > 0)),
    CONSTRAINT worker_telemetry_buckets_slots_total_max_check CHECK ((slots_total_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_max_check CHECK ((slots_used_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_sum_check CHECK ((slots_used_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_telemetry_buckets_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_buckets_p202702 (
    worker_id text CONSTRAINT worker_telemetry_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_buckets_bucket_start_not_null NOT NULL,
    sample_count bigint CONSTRAINT worker_telemetry_buckets_sample_count_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_not_null NOT NULL,
    ram_total_bytes bigint,
    ram_used_bytes_sum bigint,
    ram_used_bytes_max bigint,
    ram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_ram_sample_count_not_null NOT NULL,
    cpu_utilization_percent_sum double precision,
    cpu_utilization_percent_max double precision,
    cpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_not_null NOT NULL,
    disk_total_bytes bigint,
    disk_available_bytes_min bigint,
    slots_total_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_total_max_not_null NOT NULL,
    slots_used_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_sum_not_null NOT NULL,
    slots_used_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_slots_used_max_not_null NOT NULL,
    active_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_sum_not_null NOT NULL,
    active_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_tasks_max_not_null NOT NULL,
    queued_tasks_sum bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_not_null NOT NULL,
    queued_tasks_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_queued_tasks_max_not_null NOT NULL,
    active_downloads_max bigint DEFAULT 0 CONSTRAINT worker_telemetry_buckets_active_downloads_max_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_buckets_active_downloads_max_check CHECK ((active_downloads_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_max_check CHECK ((active_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_active_tasks_sum_check CHECK ((active_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check3 CHECK ((((ram_sample_count = 0) AND (ram_used_bytes_sum IS NULL) AND (ram_used_bytes_max IS NULL)) OR ((ram_sample_count > 0) AND (ram_used_bytes_sum IS NOT NULL) AND (ram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_check4 CHECK ((((cpu_utilization_sample_count = 0) AND (cpu_utilization_percent_sum IS NULL) AND (cpu_utilization_percent_max IS NULL)) OR ((cpu_utilization_sample_count > 0) AND (cpu_utilization_percent_sum IS NOT NULL) AND (cpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_max_check CHECK (((cpu_utilization_percent_max IS NULL) OR ((cpu_utilization_percent_max >= (0)::double precision) AND (cpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_percent_sum_check CHECK (((cpu_utilization_percent_sum IS NULL) OR (cpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_cpu_utilization_sample_count_check CHECK ((cpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_disk_available_bytes_min_check CHECK (((disk_available_bytes_min IS NULL) OR (disk_available_bytes_min >= 0))),
    CONSTRAINT worker_telemetry_buckets_disk_total_bytes_check CHECK (((disk_total_bytes IS NULL) OR (disk_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_max_check CHECK ((queued_tasks_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_queued_tasks_sum_check CHECK ((queued_tasks_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_sample_count_check CHECK ((ram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_ram_total_bytes_check CHECK (((ram_total_bytes IS NULL) OR (ram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_max_check CHECK (((ram_used_bytes_max IS NULL) OR (ram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_ram_used_bytes_sum_check CHECK (((ram_used_bytes_sum IS NULL) OR (ram_used_bytes_sum >= 0))),
    CONSTRAINT worker_telemetry_buckets_sample_count_check CHECK ((sample_count > 0)),
    CONSTRAINT worker_telemetry_buckets_slots_total_max_check CHECK ((slots_total_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_max_check CHECK ((slots_used_max >= 0)),
    CONSTRAINT worker_telemetry_buckets_slots_used_sum_check CHECK ((slots_used_sum >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_telemetry_gpu_buckets; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_gpu_buckets (
    worker_id text NOT NULL,
    bucket_start timestamp with time zone NOT NULL,
    device_id text NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_utilization_sample_cou_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_temperature_sample_cou_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_gpu_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_device_id_check CHECK ((length(btrim(device_id)) > 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
)
PARTITION BY RANGE (bucket_start);


--
-- Name: worker_telemetry_gpu_buckets_p202612; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_gpu_buckets_p202612 (
    worker_id text CONSTRAINT worker_telemetry_gpu_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_not_null NOT NULL,
    device_id text CONSTRAINT worker_telemetry_gpu_buckets_device_id_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_utilization_sample_cou_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_temperature_sample_cou_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_gpu_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_gpu_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_device_id_check CHECK ((length(btrim(device_id)) > 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_telemetry_gpu_buckets_p202701; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_gpu_buckets_p202701 (
    worker_id text CONSTRAINT worker_telemetry_gpu_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_not_null NOT NULL,
    device_id text CONSTRAINT worker_telemetry_gpu_buckets_device_id_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_utilization_sample_cou_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_temperature_sample_cou_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_gpu_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_gpu_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_device_id_check CHECK ((length(btrim(device_id)) > 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_telemetry_gpu_buckets_p202702; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_telemetry_gpu_buckets_p202702 (
    worker_id text CONSTRAINT worker_telemetry_gpu_buckets_worker_id_not_null NOT NULL,
    bucket_start timestamp with time zone CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_not_null NOT NULL,
    device_id text CONSTRAINT worker_telemetry_gpu_buckets_device_id_not_null NOT NULL,
    vram_total_bytes bigint,
    vram_used_bytes_sum bigint,
    vram_used_bytes_max bigint,
    vram_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_not_null NOT NULL,
    gpu_utilization_percent_sum double precision,
    gpu_utilization_percent_max double precision,
    gpu_utilization_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_utilization_sample_cou_not_null NOT NULL,
    gpu_temperature_celsius_sum double precision,
    gpu_temperature_celsius_max double precision,
    gpu_temperature_sample_count bigint DEFAULT 0 CONSTRAINT worker_telemetry_gpu_bucket_gpu_temperature_sample_cou_not_null NOT NULL,
    updated_at timestamp with time zone DEFAULT now() CONSTRAINT worker_telemetry_gpu_buckets_updated_at_not_null NOT NULL,
    CONSTRAINT worker_telemetry_gpu_buckets_bucket_start_check CHECK ((date_trunc('minute'::text, (bucket_start AT TIME ZONE 'UTC'::text)) = (bucket_start AT TIME ZONE 'UTC'::text))),
    CONSTRAINT worker_telemetry_gpu_buckets_check CHECK ((((vram_sample_count = 0) AND (vram_used_bytes_sum IS NULL) AND (vram_used_bytes_max IS NULL)) OR ((vram_sample_count > 0) AND (vram_used_bytes_sum IS NOT NULL) AND (vram_used_bytes_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check1 CHECK ((((gpu_utilization_sample_count = 0) AND (gpu_utilization_percent_sum IS NULL) AND (gpu_utilization_percent_max IS NULL)) OR ((gpu_utilization_sample_count > 0) AND (gpu_utilization_percent_sum IS NOT NULL) AND (gpu_utilization_percent_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_check2 CHECK ((((gpu_temperature_sample_count = 0) AND (gpu_temperature_celsius_sum IS NULL) AND (gpu_temperature_celsius_max IS NULL)) OR ((gpu_temperature_sample_count > 0) AND (gpu_temperature_celsius_sum IS NOT NULL) AND (gpu_temperature_celsius_max IS NOT NULL)))),
    CONSTRAINT worker_telemetry_gpu_buckets_device_id_check CHECK ((length(btrim(device_id)) > 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_temperature_sample_count_check CHECK ((gpu_temperature_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_max_check CHECK (((gpu_utilization_percent_max IS NULL) OR ((gpu_utilization_percent_max >= (0)::double precision) AND (gpu_utilization_percent_max <= (100)::double precision)))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_percent_sum_check CHECK (((gpu_utilization_percent_sum IS NULL) OR (gpu_utilization_percent_sum >= (0)::double precision))),
    CONSTRAINT worker_telemetry_gpu_buckets_gpu_utilization_sample_count_check CHECK ((gpu_utilization_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_sample_count_check CHECK ((vram_sample_count >= 0)),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_total_bytes_check CHECK (((vram_total_bytes IS NULL) OR (vram_total_bytes >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_max_check CHECK (((vram_used_bytes_max IS NULL) OR (vram_used_bytes_max >= 0))),
    CONSTRAINT worker_telemetry_gpu_buckets_vram_used_bytes_sum_check CHECK (((vram_used_bytes_sum IS NULL) OR (vram_used_bytes_sum >= 0)))
);


--
-- Name: worker_transfer_grants; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.worker_transfer_grants (
    token_hash text NOT NULL,
    direction text NOT NULL,
    worker_id text NOT NULL,
    task_id text NOT NULL,
    principal text,
    source_kind text,
    artifact_id text,
    ephemeral_key text,
    max_bytes bigint,
    allowed_mime_prefixes_json jsonb,
    status text DEFAULT 'active'::text NOT NULL,
    upload_receipt text,
    result_artifact_id text,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    consumed_at timestamp with time zone,
    CONSTRAINT worker_transfer_grants_allowed_mime_prefixes_json_check CHECK (((allowed_mime_prefixes_json IS NULL) OR (jsonb_typeof(allowed_mime_prefixes_json) = 'array'::text))),
    CONSTRAINT worker_transfer_grants_check CHECK ((((direction = 'download'::text) AND (source_kind IS NOT NULL) AND (((source_kind = 'artifact'::text) AND (artifact_id IS NOT NULL) AND (ephemeral_key IS NULL)) OR ((source_kind = 'ephemeral_file'::text) AND (artifact_id IS NULL) AND (ephemeral_key IS NOT NULL))) AND (max_bytes IS NULL) AND (allowed_mime_prefixes_json IS NULL) AND (upload_receipt IS NULL) AND (result_artifact_id IS NULL)) OR ((direction = 'upload'::text) AND (source_kind IS NULL) AND (artifact_id IS NULL) AND (ephemeral_key IS NULL) AND (principal IS NOT NULL) AND (max_bytes IS NOT NULL) AND (allowed_mime_prefixes_json IS NOT NULL)))),
    CONSTRAINT worker_transfer_grants_direction_check CHECK ((direction = ANY (ARRAY['download'::text, 'upload'::text]))),
    CONSTRAINT worker_transfer_grants_ephemeral_key_check CHECK (((ephemeral_key IS NULL) OR (length(btrim(ephemeral_key)) > 0))),
    CONSTRAINT worker_transfer_grants_max_bytes_check CHECK (((max_bytes IS NULL) OR (max_bytes > 0))),
    CONSTRAINT worker_transfer_grants_principal_check CHECK (((principal IS NULL) OR (length(btrim(principal)) > 0))),
    CONSTRAINT worker_transfer_grants_source_kind_check CHECK (((source_kind IS NULL) OR (source_kind = ANY (ARRAY['artifact'::text, 'ephemeral_file'::text])))),
    CONSTRAINT worker_transfer_grants_status_check CHECK ((status = ANY (ARRAY['active'::text, 'consumed'::text, 'revoked'::text]))),
    CONSTRAINT worker_transfer_grants_task_id_check CHECK ((length(btrim(task_id)) > 0)),
    CONSTRAINT worker_transfer_grants_token_hash_check CHECK ((length(btrim(token_hash)) > 0)),
    CONSTRAINT worker_transfer_grants_upload_receipt_check CHECK (((upload_receipt IS NULL) OR (length(btrim(upload_receipt)) > 0)))
);


--
-- Name: workers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.workers (
    id text NOT NULL,
    deployment_mode text NOT NULL,
    name text NOT NULL,
    notes text DEFAULT ''::text NOT NULL,
    tags jsonb DEFAULT '[]'::jsonb NOT NULL,
    admin_state text NOT NULL,
    node_policy jsonb DEFAULT '{}'::jsonb NOT NULL,
    cost_config_json jsonb,
    hardware_snapshot jsonb,
    runtime_snapshot jsonb,
    last_seen_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workers_admin_state_check CHECK ((admin_state = ANY (ARRAY['pending'::text, 'active'::text, 'draining'::text, 'disabled'::text, 'revoked'::text]))),
    CONSTRAINT workers_cost_config_json_check CHECK (((cost_config_json IS NULL) OR (jsonb_typeof(cost_config_json) = 'object'::text))),
    CONSTRAINT workers_deployment_mode_check CHECK ((deployment_mode = ANY (ARRAY['managed_sidecar'::text, 'remote'::text]))),
    CONSTRAINT workers_hardware_snapshot_check CHECK (((hardware_snapshot IS NULL) OR (jsonb_typeof(hardware_snapshot) = 'object'::text))),
    CONSTRAINT workers_id_check CHECK ((length(btrim(id)) > 0)),
    CONSTRAINT workers_name_check CHECK ((length(btrim(name)) > 0)),
    CONSTRAINT workers_node_policy_check CHECK ((jsonb_typeof(node_policy) = 'object'::text)),
    CONSTRAINT workers_runtime_snapshot_check CHECK (((runtime_snapshot IS NULL) OR (jsonb_typeof(runtime_snapshot) = 'object'::text))),
    CONSTRAINT workers_tags_check CHECK ((jsonb_typeof(tags) = 'array'::text))
)
WITH (fillfactor='85', toast_tuple_target='128');


--
-- Name: audit_events_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: audit_events_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: audit_events_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: billing_entries_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries ATTACH PARTITION public.billing_entries_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: billing_entries_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries ATTACH PARTITION public.billing_entries_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: billing_entries_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries ATTACH PARTITION public.billing_entries_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: credential_mapping_reuses_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: credential_mapping_reuses_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: credential_mapping_reuses_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: credential_mapping_reuses_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: credential_mapping_reuses_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: credential_mapping_reuses_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: credential_mapping_reuses_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: credential_mapping_reuses_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: credential_mapping_reuses_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses ATTACH PARTITION public.credential_mapping_reuses_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: history_search_interactions_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: history_search_interactions_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: history_search_interactions_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: history_search_interactions_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: history_search_interactions_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: history_search_interactions_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: history_search_interactions_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: history_search_interactions_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: history_search_interactions_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions ATTACH PARTITION public.history_search_interactions_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: history_search_segments_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: history_search_segments_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: history_search_segments_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: history_search_segments_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: history_search_segments_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: history_search_segments_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: history_search_segments_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: history_search_segments_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: history_search_segments_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments ATTACH PARTITION public.history_search_segments_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: inference_run_observations_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: inference_run_observations_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: inference_run_observations_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: inference_run_observations_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: inference_run_observations_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: inference_run_observations_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: inference_run_observations_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: inference_run_observations_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: inference_run_observations_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations ATTACH PARTITION public.inference_run_observations_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: interaction_observations_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: interaction_observations_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: interaction_observations_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: interaction_observations_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: interaction_observations_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: interaction_observations_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: interaction_observations_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: interaction_observations_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: interaction_observations_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations ATTACH PARTITION public.interaction_observations_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: model_turn_observations_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: model_turn_observations_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: model_turn_observations_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: model_turn_observations_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: model_turn_observations_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: model_turn_observations_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: model_turn_observations_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: model_turn_observations_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: model_turn_observations_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations ATTACH PARTITION public.model_turn_observations_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: observation_ephemeral_refs_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: observation_ephemeral_refs_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: observation_ephemeral_refs_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: observation_ephemeral_refs_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: observation_ephemeral_refs_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: observation_ephemeral_refs_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: observation_ephemeral_refs_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: observation_ephemeral_refs_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: observation_ephemeral_refs_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs ATTACH PARTITION public.observation_ephemeral_refs_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: observation_event_contents_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: observation_event_contents_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: observation_event_contents_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: observation_event_contents_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: observation_event_contents_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: observation_event_contents_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: observation_event_contents_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: observation_event_contents_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: observation_event_contents_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents ATTACH PARTITION public.observation_event_contents_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: observation_events_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: observation_events_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: observation_events_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: observation_events_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: observation_events_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: observation_events_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: observation_events_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: observation_events_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: observation_events_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events ATTACH PARTITION public.observation_events_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: observation_tail_sources_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: observation_tail_sources_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: observation_tail_sources_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: observation_tail_sources_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: observation_tail_sources_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: observation_tail_sources_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: observation_tail_sources_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: observation_tail_sources_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: observation_tail_sources_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources ATTACH PARTITION public.observation_tail_sources_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: provider_allowance_samples_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples ATTACH PARTITION public.provider_allowance_samples_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: provider_allowance_samples_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples ATTACH PARTITION public.provider_allowance_samples_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: provider_allowance_samples_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples ATTACH PARTITION public.provider_allowance_samples_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: provider_allowance_samples_v2_p202611; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2 ATTACH PARTITION public.provider_allowance_samples_v2_p202611 FOR VALUES FROM ('2026-11-01 00:00:00+00') TO ('2026-12-01 00:00:00+00');


--
-- Name: provider_allowance_samples_v2_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2 ATTACH PARTITION public.provider_allowance_samples_v2_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: provider_allowance_samples_v2_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2 ATTACH PARTITION public.provider_allowance_samples_v2_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: provider_allowance_samples_v2_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2 ATTACH PARTITION public.provider_allowance_samples_v2_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: rejected_request_observations_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: rejected_request_observations_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: rejected_request_observations_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: rejected_request_observations_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: rejected_request_observations_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: rejected_request_observations_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: rejected_request_observations_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: rejected_request_observations_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: rejected_request_observations_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations ATTACH PARTITION public.rejected_request_observations_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: target_attempt_observations_p20261229; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20261229 FOR VALUES FROM ('2026-12-29') TO ('2026-12-30');


--
-- Name: target_attempt_observations_p20261230; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20261230 FOR VALUES FROM ('2026-12-30') TO ('2026-12-31');


--
-- Name: target_attempt_observations_p20261231; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20261231 FOR VALUES FROM ('2026-12-31') TO ('2027-01-01');


--
-- Name: target_attempt_observations_p20270101; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270101 FOR VALUES FROM ('2027-01-01') TO ('2027-01-02');


--
-- Name: target_attempt_observations_p20270102; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270102 FOR VALUES FROM ('2027-01-02') TO ('2027-01-03');


--
-- Name: target_attempt_observations_p20270103; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270103 FOR VALUES FROM ('2027-01-03') TO ('2027-01-04');


--
-- Name: target_attempt_observations_p20270104; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270104 FOR VALUES FROM ('2027-01-04') TO ('2027-01-05');


--
-- Name: target_attempt_observations_p20270105; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270105 FOR VALUES FROM ('2027-01-05') TO ('2027-01-06');


--
-- Name: target_attempt_observations_p20270106; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations ATTACH PARTITION public.target_attempt_observations_p20270106 FOR VALUES FROM ('2027-01-06') TO ('2027-01-07');


--
-- Name: worker_telemetry_buckets_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets ATTACH PARTITION public.worker_telemetry_buckets_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: worker_telemetry_buckets_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets ATTACH PARTITION public.worker_telemetry_buckets_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: worker_telemetry_buckets_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets ATTACH PARTITION public.worker_telemetry_buckets_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: worker_telemetry_gpu_buckets_p202612; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202612 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: worker_telemetry_gpu_buckets_p202701; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202701 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: worker_telemetry_gpu_buckets_p202702; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202702 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: admin_identity admin_identity_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.admin_identity
    ADD CONSTRAINT admin_identity_pkey PRIMARY KEY (singleton_id);


--
-- Name: admin_identity admin_identity_username_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.admin_identity
    ADD CONSTRAINT admin_identity_username_key UNIQUE (username);


--
-- Name: admin_sessions admin_sessions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.admin_sessions
    ADD CONSTRAINT admin_sessions_pkey PRIMARY KEY (id);


--
-- Name: admin_sessions admin_sessions_refresh_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.admin_sessions
    ADD CONSTRAINT admin_sessions_refresh_hash_key UNIQUE (refresh_hash);


--
-- Name: agent_definition_configs agent_definition_configs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_definition_configs
    ADD CONSTRAINT agent_definition_configs_pkey PRIMARY KEY (definition_id);


--
-- Name: agent_definition_revisions agent_definition_revisions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_definition_revisions
    ADD CONSTRAINT agent_definition_revisions_pkey PRIMARY KEY (definition_id, version);


--
-- Name: agent_definition_revisions agent_definition_revisions_slug_version_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_definition_revisions
    ADD CONSTRAINT agent_definition_revisions_slug_version_key UNIQUE (slug, version);


--
-- Name: api_keys api_keys_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_pkey PRIMARY KEY (id);


--
-- Name: artifact_derivatives artifact_derivatives_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_derivatives
    ADD CONSTRAINT artifact_derivatives_pkey PRIMARY KEY (source_artifact_id, derivative_kind, scope_principal, derivative_key);


--
-- Name: artifact_download_grants artifact_download_grants_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_download_grants
    ADD CONSTRAINT artifact_download_grants_pkey PRIMARY KEY (token_hash);


--
-- Name: artifacts artifacts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT artifacts_pkey PRIMARY KEY (id);


--
-- Name: audit_events audit_events_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events
    ADD CONSTRAINT audit_events_pkey PRIMARY KEY (occurred_at, event_id);


--
-- Name: audit_events_p202612 audit_events_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_p202612
    ADD CONSTRAINT audit_events_p202612_pkey PRIMARY KEY (occurred_at, event_id);


--
-- Name: audit_events_p202701 audit_events_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_p202701
    ADD CONSTRAINT audit_events_p202701_pkey PRIMARY KEY (occurred_at, event_id);


--
-- Name: audit_events_p202702 audit_events_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_p202702
    ADD CONSTRAINT audit_events_p202702_pkey PRIMARY KEY (occurred_at, event_id);


--
-- Name: billing_entries billing_entries_charged_at_attempt_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries
    ADD CONSTRAINT billing_entries_charged_at_attempt_id_key UNIQUE (charged_at, attempt_id);


--
-- Name: billing_entries_p202612 billing_entries_p202612_charged_at_attempt_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202612
    ADD CONSTRAINT billing_entries_p202612_charged_at_attempt_id_key UNIQUE (charged_at, attempt_id);


--
-- Name: billing_entries billing_entries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries
    ADD CONSTRAINT billing_entries_pkey PRIMARY KEY (charged_at, id);


--
-- Name: billing_entries_p202612 billing_entries_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202612
    ADD CONSTRAINT billing_entries_p202612_pkey PRIMARY KEY (charged_at, id);


--
-- Name: billing_entries_p202701 billing_entries_p202701_charged_at_attempt_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202701
    ADD CONSTRAINT billing_entries_p202701_charged_at_attempt_id_key UNIQUE (charged_at, attempt_id);


--
-- Name: billing_entries_p202701 billing_entries_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202701
    ADD CONSTRAINT billing_entries_p202701_pkey PRIMARY KEY (charged_at, id);


--
-- Name: billing_entries_p202702 billing_entries_p202702_charged_at_attempt_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202702
    ADD CONSTRAINT billing_entries_p202702_charged_at_attempt_id_key UNIQUE (charged_at, attempt_id);


--
-- Name: billing_entries_p202702 billing_entries_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.billing_entries_p202702
    ADD CONSTRAINT billing_entries_p202702_pkey PRIMARY KEY (charged_at, id);


--
-- Name: cli_grants cli_grants_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cli_grants
    ADD CONSTRAINT cli_grants_pkey PRIMARY KEY (id);


--
-- Name: cli_grants cli_grants_token_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.cli_grants
    ADD CONSTRAINT cli_grants_token_hash_key UNIQUE (token_hash);


--
-- Name: content_scopes content_scopes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.content_scopes
    ADD CONSTRAINT content_scopes_pkey PRIMARY KEY (id);


--
-- Name: content_scopes content_scopes_principal_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.content_scopes
    ADD CONSTRAINT content_scopes_principal_key UNIQUE (principal);


--
-- Name: contents contents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contents
    ADD CONSTRAINT contents_pkey PRIMARY KEY (id);


--
-- Name: contents contents_scope_id_digest_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contents
    ADD CONSTRAINT contents_scope_id_digest_key UNIQUE (scope_id, digest);


--
-- Name: contents contents_scope_id_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contents
    ADD CONSTRAINT contents_scope_id_id_key UNIQUE (scope_id, id);


--
-- Name: credential_custom_rules credential_custom_rules_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_custom_rules
    ADD CONSTRAINT credential_custom_rules_pkey PRIMARY KEY (id);


--
-- Name: credential_mapping_reuses credential_mapping_reuses_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses
    ADD CONSTRAINT credential_mapping_reuses_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20261229 credential_mapping_reuses_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261229
    ADD CONSTRAINT credential_mapping_reuses_p20261229_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20261230 credential_mapping_reuses_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261230
    ADD CONSTRAINT credential_mapping_reuses_p20261230_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20261231 credential_mapping_reuses_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261231
    ADD CONSTRAINT credential_mapping_reuses_p20261231_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270101 credential_mapping_reuses_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270101
    ADD CONSTRAINT credential_mapping_reuses_p20270101_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270102 credential_mapping_reuses_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270102
    ADD CONSTRAINT credential_mapping_reuses_p20270102_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270103 credential_mapping_reuses_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270103
    ADD CONSTRAINT credential_mapping_reuses_p20270103_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270104 credential_mapping_reuses_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270104
    ADD CONSTRAINT credential_mapping_reuses_p20270104_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270105 credential_mapping_reuses_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270105
    ADD CONSTRAINT credential_mapping_reuses_p20270105_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: credential_mapping_reuses_p20270106 credential_mapping_reuses_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270106
    ADD CONSTRAINT credential_mapping_reuses_p20270106_pkey PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day);


--
-- Name: ephemeral_auth_flows ephemeral_auth_flows_lookup_key_hash_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.ephemeral_auth_flows
    ADD CONSTRAINT ephemeral_auth_flows_lookup_key_hash_key UNIQUE (lookup_key_hash);


--
-- Name: ephemeral_auth_flows ephemeral_auth_flows_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.ephemeral_auth_flows
    ADD CONSTRAINT ephemeral_auth_flows_pkey PRIMARY KEY (id);


--
-- Name: history_marker_contents history_marker_contents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_marker_contents
    ADD CONSTRAINT history_marker_contents_pkey PRIMARY KEY (reference, ordinal);


--
-- Name: history_marker_contents history_marker_contents_reference_content_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_marker_contents
    ADD CONSTRAINT history_marker_contents_reference_content_id_key UNIQUE (reference, content_id);


--
-- Name: history_markers history_markers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_markers
    ADD CONSTRAINT history_markers_pkey PRIMARY KEY (reference);


--
-- Name: history_retention_watermarks history_retention_watermarks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_retention_watermarks
    ADD CONSTRAINT history_retention_watermarks_pkey PRIMARY KEY (name);


--
-- Name: history_search_interactions history_search_interactions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions
    ADD CONSTRAINT history_search_interactions_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20261229 history_search_interactions_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261229
    ADD CONSTRAINT history_search_interactions_p20261229_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20261230 history_search_interactions_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261230
    ADD CONSTRAINT history_search_interactions_p20261230_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20261231 history_search_interactions_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261231
    ADD CONSTRAINT history_search_interactions_p20261231_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270101 history_search_interactions_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270101
    ADD CONSTRAINT history_search_interactions_p20270101_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270102 history_search_interactions_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270102
    ADD CONSTRAINT history_search_interactions_p20270102_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270103 history_search_interactions_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270103
    ADD CONSTRAINT history_search_interactions_p20270103_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270104 history_search_interactions_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270104
    ADD CONSTRAINT history_search_interactions_p20270104_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270105 history_search_interactions_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270105
    ADD CONSTRAINT history_search_interactions_p20270105_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_interactions_p20270106 history_search_interactions_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270106
    ADD CONSTRAINT history_search_interactions_p20270106_pkey PRIMARY KEY (partition_day, interaction_id);


--
-- Name: history_search_segments history_search_segments_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments
    ADD CONSTRAINT history_search_segments_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20261229 history_search_segments_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261229
    ADD CONSTRAINT history_search_segments_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20261230 history_search_segments_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261230
    ADD CONSTRAINT history_search_segments_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20261231 history_search_segments_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261231
    ADD CONSTRAINT history_search_segments_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments history_search_segments_partition_day_event_sequence_segmen_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments
    ADD CONSTRAINT history_search_segments_partition_day_event_sequence_segmen_key UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20261229 history_search_segments_p2026_partition_day_event_sequence__key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261229
    ADD CONSTRAINT history_search_segments_p2026_partition_day_event_sequence__key UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20261230 history_search_segments_p2026_partition_day_event_sequence_key1; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261230
    ADD CONSTRAINT history_search_segments_p2026_partition_day_event_sequence_key1 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20261231 history_search_segments_p2026_partition_day_event_sequence_key2; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261231
    ADD CONSTRAINT history_search_segments_p2026_partition_day_event_sequence_key2 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270101 history_search_segments_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270101
    ADD CONSTRAINT history_search_segments_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270102 history_search_segments_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270102
    ADD CONSTRAINT history_search_segments_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270103 history_search_segments_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270103
    ADD CONSTRAINT history_search_segments_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270104 history_search_segments_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270104
    ADD CONSTRAINT history_search_segments_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270105 history_search_segments_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270105
    ADD CONSTRAINT history_search_segments_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270106 history_search_segments_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270106
    ADD CONSTRAINT history_search_segments_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: history_search_segments_p20270101 history_search_segments_p2027_partition_day_event_sequence__key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270101
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence__key UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270102 history_search_segments_p2027_partition_day_event_sequence_key1; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270102
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence_key1 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270103 history_search_segments_p2027_partition_day_event_sequence_key2; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270103
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence_key2 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270104 history_search_segments_p2027_partition_day_event_sequence_key3; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270104
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence_key3 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270105 history_search_segments_p2027_partition_day_event_sequence_key4; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270105
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence_key4 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: history_search_segments_p20270106 history_search_segments_p2027_partition_day_event_sequence_key5; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270106
    ADD CONSTRAINT history_search_segments_p2027_partition_day_event_sequence_key5 UNIQUE (partition_day, event_sequence, segment_ordinal);


--
-- Name: inference_run_observations inference_run_observations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations
    ADD CONSTRAINT inference_run_observations_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20261229 inference_run_observations_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261229
    ADD CONSTRAINT inference_run_observations_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20261230 inference_run_observations_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261230
    ADD CONSTRAINT inference_run_observations_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20261231 inference_run_observations_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261231
    ADD CONSTRAINT inference_run_observations_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270101 inference_run_observations_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270101
    ADD CONSTRAINT inference_run_observations_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270102 inference_run_observations_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270102
    ADD CONSTRAINT inference_run_observations_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270103 inference_run_observations_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270103
    ADD CONSTRAINT inference_run_observations_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270104 inference_run_observations_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270104
    ADD CONSTRAINT inference_run_observations_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270105 inference_run_observations_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270105
    ADD CONSTRAINT inference_run_observations_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: inference_run_observations_p20270106 inference_run_observations_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270106
    ADD CONSTRAINT inference_run_observations_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: instance_window_counts instance_window_counts_instance_id_shard_id_cumulative_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.instance_window_counts
    ADD CONSTRAINT instance_window_counts_instance_id_shard_id_cumulative_key UNIQUE (instance_id, shard_id, cumulative);


--
-- Name: instance_window_counts instance_window_counts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.instance_window_counts
    ADD CONSTRAINT instance_window_counts_pkey PRIMARY KEY (instance_id, shard_id, started_at);


--
-- Name: instance_window_minute_buckets instance_window_minute_buckets_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.instance_window_minute_buckets
    ADD CONSTRAINT instance_window_minute_buckets_pkey PRIMARY KEY (instance_id, bucket_minute, shard);


--
-- Name: instance_window_shard_state instance_window_shard_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.instance_window_shard_state
    ADD CONSTRAINT instance_window_shard_state_pkey PRIMARY KEY (instance_id, shard_id);


--
-- Name: instance_window_state instance_window_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.instance_window_state
    ADD CONSTRAINT instance_window_state_pkey PRIMARY KEY (instance_id);


--
-- Name: interaction_observations interaction_observations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations
    ADD CONSTRAINT interaction_observations_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20261229 interaction_observations_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20261229
    ADD CONSTRAINT interaction_observations_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20261230 interaction_observations_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20261230
    ADD CONSTRAINT interaction_observations_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20261231 interaction_observations_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20261231
    ADD CONSTRAINT interaction_observations_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270101 interaction_observations_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270101
    ADD CONSTRAINT interaction_observations_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270102 interaction_observations_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270102
    ADD CONSTRAINT interaction_observations_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270103 interaction_observations_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270103
    ADD CONSTRAINT interaction_observations_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270104 interaction_observations_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270104
    ADD CONSTRAINT interaction_observations_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270105 interaction_observations_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270105
    ADD CONSTRAINT interaction_observations_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: interaction_observations_p20270106 interaction_observations_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.interaction_observations_p20270106
    ADD CONSTRAINT interaction_observations_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_backends model_backends_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_backends
    ADD CONSTRAINT model_backends_pkey PRIMARY KEY (id);


--
-- Name: model_changes model_changes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_changes
    ADD CONSTRAINT model_changes_pkey PRIMARY KEY (id);


--
-- Name: model_rollups_15m model_rollups_15m_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_rollups_15m
    ADD CONSTRAINT model_rollups_15m_pkey PRIMARY KEY (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key);


--
-- Name: model_turn_observations model_turn_observations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations
    ADD CONSTRAINT model_turn_observations_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20261229 model_turn_observations_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261229
    ADD CONSTRAINT model_turn_observations_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20261230 model_turn_observations_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261230
    ADD CONSTRAINT model_turn_observations_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20261231 model_turn_observations_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261231
    ADD CONSTRAINT model_turn_observations_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270101 model_turn_observations_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270101
    ADD CONSTRAINT model_turn_observations_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270102 model_turn_observations_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270102
    ADD CONSTRAINT model_turn_observations_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270103 model_turn_observations_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270103
    ADD CONSTRAINT model_turn_observations_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270104 model_turn_observations_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270104
    ADD CONSTRAINT model_turn_observations_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270105 model_turn_observations_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270105
    ADD CONSTRAINT model_turn_observations_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: model_turn_observations_p20270106 model_turn_observations_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270106
    ADD CONSTRAINT model_turn_observations_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: models models_model_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.models
    ADD CONSTRAINT models_model_id_key UNIQUE (model_id);


--
-- Name: models models_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.models
    ADD CONSTRAINT models_pkey PRIMARY KEY (id);


--
-- Name: native_compaction_sources native_compaction_sources_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compaction_sources
    ADD CONSTRAINT native_compaction_sources_pkey PRIMARY KEY (record_id, source_id);


--
-- Name: native_compaction_states native_compaction_states_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compaction_states
    ADD CONSTRAINT native_compaction_states_pkey PRIMARY KEY (record_id, fingerprint);


--
-- Name: native_compactions native_compactions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compactions
    ADD CONSTRAINT native_compactions_pkey PRIMARY KEY (id);


--
-- Name: observation_ephemeral_refs observation_ephemeral_refs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs
    ADD CONSTRAINT observation_ephemeral_refs_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20261229 observation_ephemeral_refs_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261229
    ADD CONSTRAINT observation_ephemeral_refs_p20261229_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20261230 observation_ephemeral_refs_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261230
    ADD CONSTRAINT observation_ephemeral_refs_p20261230_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20261231 observation_ephemeral_refs_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261231
    ADD CONSTRAINT observation_ephemeral_refs_p20261231_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270101 observation_ephemeral_refs_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270101
    ADD CONSTRAINT observation_ephemeral_refs_p20270101_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270102 observation_ephemeral_refs_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270102
    ADD CONSTRAINT observation_ephemeral_refs_p20270102_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270103 observation_ephemeral_refs_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270103
    ADD CONSTRAINT observation_ephemeral_refs_p20270103_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270104 observation_ephemeral_refs_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270104
    ADD CONSTRAINT observation_ephemeral_refs_p20270104_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270105 observation_ephemeral_refs_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270105
    ADD CONSTRAINT observation_ephemeral_refs_p20270105_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_ephemeral_refs_p20270106 observation_ephemeral_refs_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270106
    ADD CONSTRAINT observation_ephemeral_refs_p20270106_pkey PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day);


--
-- Name: observation_event_contents observation_event_contents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents
    ADD CONSTRAINT observation_event_contents_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20261229 observation_event_contents_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261229
    ADD CONSTRAINT observation_event_contents_p20261229_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20261230 observation_event_contents_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261230
    ADD CONSTRAINT observation_event_contents_p20261230_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20261231 observation_event_contents_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261231
    ADD CONSTRAINT observation_event_contents_p20261231_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270101 observation_event_contents_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270101
    ADD CONSTRAINT observation_event_contents_p20270101_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270102 observation_event_contents_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270102
    ADD CONSTRAINT observation_event_contents_p20270102_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270103 observation_event_contents_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270103
    ADD CONSTRAINT observation_event_contents_p20270103_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270104 observation_event_contents_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270104
    ADD CONSTRAINT observation_event_contents_p20270104_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270105 observation_event_contents_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270105
    ADD CONSTRAINT observation_event_contents_p20270105_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_contents_p20270106 observation_event_contents_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270106
    ADD CONSTRAINT observation_event_contents_p20270106_pkey PRIMARY KEY (sequence, ordinal, partition_day);


--
-- Name: observation_event_keys observation_event_keys_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_keys
    ADD CONSTRAINT observation_event_keys_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events observation_events_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events
    ADD CONSTRAINT observation_events_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20261229 observation_events_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261229
    ADD CONSTRAINT observation_events_p20261229_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20261230 observation_events_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261230
    ADD CONSTRAINT observation_events_p20261230_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20261231 observation_events_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261231
    ADD CONSTRAINT observation_events_p20261231_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270101 observation_events_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270101
    ADD CONSTRAINT observation_events_p20270101_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270102 observation_events_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270102
    ADD CONSTRAINT observation_events_p20270102_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270103 observation_events_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270103
    ADD CONSTRAINT observation_events_p20270103_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270104 observation_events_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270104
    ADD CONSTRAINT observation_events_p20270104_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270105 observation_events_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270105
    ADD CONSTRAINT observation_events_p20270105_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_events_p20270106 observation_events_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270106
    ADD CONSTRAINT observation_events_p20270106_pkey PRIMARY KEY (sequence, partition_day);


--
-- Name: observation_member_index observation_member_index_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_member_index
    ADD CONSTRAINT observation_member_index_pkey PRIMARY KEY (partition_day, id);


--
-- Name: observation_tail_source_index observation_tail_source_index_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_source_index
    ADD CONSTRAINT observation_tail_source_index_pkey PRIMARY KEY (partition_day, run_id);


--
-- Name: observation_tail_sources observation_tail_sources_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources
    ADD CONSTRAINT observation_tail_sources_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20261229 observation_tail_sources_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261229
    ADD CONSTRAINT observation_tail_sources_p20261229_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20261230 observation_tail_sources_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261230
    ADD CONSTRAINT observation_tail_sources_p20261230_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20261231 observation_tail_sources_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261231
    ADD CONSTRAINT observation_tail_sources_p20261231_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270101 observation_tail_sources_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270101
    ADD CONSTRAINT observation_tail_sources_p20270101_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270102 observation_tail_sources_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270102
    ADD CONSTRAINT observation_tail_sources_p20270102_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270103 observation_tail_sources_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270103
    ADD CONSTRAINT observation_tail_sources_p20270103_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270104 observation_tail_sources_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270104
    ADD CONSTRAINT observation_tail_sources_p20270104_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270105 observation_tail_sources_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270105
    ADD CONSTRAINT observation_tail_sources_p20270105_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: observation_tail_sources_p20270106 observation_tail_sources_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270106
    ADD CONSTRAINT observation_tail_sources_p20270106_pkey PRIMARY KEY (run_id, partition_day);


--
-- Name: project_models project_models_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.project_models
    ADD CONSTRAINT project_models_pkey PRIMARY KEY (project_id, model_id);


--
-- Name: projects projects_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.projects
    ADD CONSTRAINT projects_pkey PRIMARY KEY (id) INCLUDE (tenant_id, is_enabled, rpm_limit, spend_limit_nanos, allow_all_models);


--
-- Name: prompt_admission_epoch prompt_admission_epoch_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.prompt_admission_epoch
    ADD CONSTRAINT prompt_admission_epoch_pkey PRIMARY KEY (id);


--
-- Name: prompt_admissions prompt_admissions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.prompt_admissions
    ADD CONSTRAINT prompt_admissions_pkey PRIMARY KEY (id);


--
-- Name: prompt_admissions prompt_admissions_principal_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.prompt_admissions
    ADD CONSTRAINT prompt_admissions_principal_id_key UNIQUE (principal, id);


--
-- Name: provider_account_holds provider_account_holds_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_account_holds
    ADD CONSTRAINT provider_account_holds_pkey PRIMARY KEY (provider_id);


--
-- Name: provider_allowance_latest provider_allowance_latest_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_latest
    ADD CONSTRAINT provider_allowance_latest_pkey PRIMARY KEY (provider_id);


--
-- Name: provider_allowance_reset_baselines provider_allowance_reset_baselines_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_reset_baselines
    ADD CONSTRAINT provider_allowance_reset_baselines_pkey PRIMARY KEY (provider_id);


--
-- Name: provider_allowance_reset_requests provider_allowance_reset_requests_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_reset_requests
    ADD CONSTRAINT provider_allowance_reset_requests_pkey PRIMARY KEY (provider_id, request_id);


--
-- Name: provider_allowance_samples provider_allowance_samples_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples
    ADD CONSTRAINT provider_allowance_samples_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_p202612 provider_allowance_samples_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_p202612
    ADD CONSTRAINT provider_allowance_samples_p202612_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_p202701 provider_allowance_samples_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_p202701
    ADD CONSTRAINT provider_allowance_samples_p202701_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_p202702 provider_allowance_samples_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_p202702
    ADD CONSTRAINT provider_allowance_samples_p202702_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_v2 provider_allowance_samples_v2_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2
    ADD CONSTRAINT provider_allowance_samples_v2_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_v2_p202611 provider_allowance_samples_v2_p202611_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2_p202611
    ADD CONSTRAINT provider_allowance_samples_v2_p202611_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_v2_p202612 provider_allowance_samples_v2_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2_p202612
    ADD CONSTRAINT provider_allowance_samples_v2_p202612_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_v2_p202701 provider_allowance_samples_v2_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2_p202701
    ADD CONSTRAINT provider_allowance_samples_v2_p202701_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_samples_v2_p202702 provider_allowance_samples_v2_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_samples_v2_p202702
    ADD CONSTRAINT provider_allowance_samples_v2_p202702_pkey PRIMARY KEY (sampled_at, id);


--
-- Name: provider_allowance_suspensions provider_allowance_suspensions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_suspensions
    ADD CONSTRAINT provider_allowance_suspensions_pkey PRIMARY KEY (id);


--
-- Name: provider_cost_plans provider_cost_plans_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_cost_plans
    ADD CONSTRAINT provider_cost_plans_pkey PRIMARY KEY (id);


--
-- Name: provider_model_cost_rules provider_model_cost_rules_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_cost_rules
    ADD CONSTRAINT provider_model_cost_rules_pkey PRIMARY KEY (provider_id, model_id, rule_index);


--
-- Name: provider_model_cost_rules provider_model_cost_rules_provider_id_model_id_rule_kind_th_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_cost_rules
    ADD CONSTRAINT provider_model_cost_rules_provider_id_model_id_rule_kind_th_key UNIQUE (provider_id, model_id, rule_kind, threshold_tokens);


--
-- Name: provider_model_fingerprints provider_model_fingerprints_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_fingerprints
    ADD CONSTRAINT provider_model_fingerprints_pkey PRIMARY KEY (provider_id, model_id);


--
-- Name: provider_model_sync_state provider_model_sync_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_sync_state
    ADD CONSTRAINT provider_model_sync_state_pkey PRIMARY KEY (provider_id);


--
-- Name: provider_models provider_models_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_models
    ADD CONSTRAINT provider_models_pkey PRIMARY KEY (provider_id, model_id);


--
-- Name: provider_oauth_credentials provider_oauth_credentials_connection_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_oauth_credentials
    ADD CONSTRAINT provider_oauth_credentials_connection_id_key UNIQUE (connection_id);


--
-- Name: provider_oauth_credentials provider_oauth_credentials_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_oauth_credentials
    ADD CONSTRAINT provider_oauth_credentials_pkey PRIMARY KEY (provider_id);


--
-- Name: providers providers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.providers
    ADD CONSTRAINT providers_pkey PRIMARY KEY (id);


--
-- Name: public_tool_executions public_tool_executions_marker_reference_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.public_tool_executions
    ADD CONSTRAINT public_tool_executions_marker_reference_key UNIQUE (marker_reference);


--
-- Name: public_tool_executions public_tool_executions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.public_tool_executions
    ADD CONSTRAINT public_tool_executions_pkey PRIMARY KEY (id);


--
-- Name: rejected_request_observations rejected_request_observations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations
    ADD CONSTRAINT rejected_request_observations_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20261229 rejected_request_observations_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20261229
    ADD CONSTRAINT rejected_request_observations_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20261230 rejected_request_observations_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20261230
    ADD CONSTRAINT rejected_request_observations_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20261231 rejected_request_observations_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20261231
    ADD CONSTRAINT rejected_request_observations_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270101 rejected_request_observations_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270101
    ADD CONSTRAINT rejected_request_observations_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270102 rejected_request_observations_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270102
    ADD CONSTRAINT rejected_request_observations_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270103 rejected_request_observations_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270103
    ADD CONSTRAINT rejected_request_observations_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270104 rejected_request_observations_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270104
    ADD CONSTRAINT rejected_request_observations_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270105 rejected_request_observations_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270105
    ADD CONSTRAINT rejected_request_observations_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: rejected_request_observations_p20270106 rejected_request_observations_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rejected_request_observations_p20270106
    ADD CONSTRAINT rejected_request_observations_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: replica_leases replica_leases_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.replica_leases
    ADD CONSTRAINT replica_leases_pkey PRIMARY KEY (replica_id);


--
-- Name: reversible_redaction_mappings reversible_redaction_mappings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.reversible_redaction_mappings
    ADD CONSTRAINT reversible_redaction_mappings_pkey PRIMARY KEY (reference);


--
-- Name: rpm_window_counters rpm_window_counters_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.rpm_window_counters
    ADD CONSTRAINT rpm_window_counters_pkey PRIMARY KEY (scope, subject_id, window_start);


--
-- Name: settings settings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.settings
    ADD CONSTRAINT settings_pkey PRIMARY KEY (name);


--
-- Name: spend_ledgers spend_ledgers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.spend_ledgers
    ADD CONSTRAINT spend_ledgers_pkey PRIMARY KEY (owner_kind, owner_id);


--
-- Name: stats_rollup_outbox stats_rollup_outbox_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.stats_rollup_outbox
    ADD CONSTRAINT stats_rollup_outbox_pkey PRIMARY KEY (id);


--
-- Name: target_attempt_observations target_attempt_observations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations
    ADD CONSTRAINT target_attempt_observations_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20261229 target_attempt_observations_p20261229_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261229
    ADD CONSTRAINT target_attempt_observations_p20261229_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20261230 target_attempt_observations_p20261230_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261230
    ADD CONSTRAINT target_attempt_observations_p20261230_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20261231 target_attempt_observations_p20261231_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261231
    ADD CONSTRAINT target_attempt_observations_p20261231_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270101 target_attempt_observations_p20270101_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270101
    ADD CONSTRAINT target_attempt_observations_p20270101_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270102 target_attempt_observations_p20270102_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270102
    ADD CONSTRAINT target_attempt_observations_p20270102_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270103 target_attempt_observations_p20270103_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270103
    ADD CONSTRAINT target_attempt_observations_p20270103_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270104 target_attempt_observations_p20270104_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270104
    ADD CONSTRAINT target_attempt_observations_p20270104_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270105 target_attempt_observations_p20270105_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270105
    ADD CONSTRAINT target_attempt_observations_p20270105_pkey PRIMARY KEY (partition_day, id);


--
-- Name: target_attempt_observations_p20270106 target_attempt_observations_p20270106_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270106
    ADD CONSTRAINT target_attempt_observations_p20270106_pkey PRIMARY KEY (partition_day, id);


--
-- Name: tool_child_deliveries tool_child_deliveries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tool_child_deliveries
    ADD CONSTRAINT tool_child_deliveries_pkey PRIMARY KEY (child_id);


--
-- Name: turn_node_compactions turn_node_compactions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_compactions
    ADD CONSTRAINT turn_node_compactions_pkey PRIMARY KEY (node_pk, record_id);


--
-- Name: turn_node_contents turn_node_contents_node_pk_content_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_contents
    ADD CONSTRAINT turn_node_contents_node_pk_content_id_key UNIQUE (node_pk, content_id);


--
-- Name: turn_node_contents turn_node_contents_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_contents
    ADD CONSTRAINT turn_node_contents_pkey PRIMARY KEY (node_pk, ordinal);


--
-- Name: turn_node_markers turn_node_markers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_markers
    ADD CONSTRAINT turn_node_markers_pkey PRIMARY KEY (node_pk, reference);


--
-- Name: turn_node_redaction_mappings turn_node_redaction_mappings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_redaction_mappings
    ADD CONSTRAINT turn_node_redaction_mappings_pkey PRIMARY KEY (node_pk, reference);


--
-- Name: turn_nodes turn_nodes_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_id_key UNIQUE (id);


--
-- Name: turn_nodes turn_nodes_node_pk_scope_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_node_pk_scope_id_key UNIQUE (node_pk, scope_id);


--
-- Name: turn_nodes turn_nodes_node_pk_scope_id_kind_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_node_pk_scope_id_kind_key UNIQUE (node_pk, scope_id, kind);


--
-- Name: turn_nodes turn_nodes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_pkey PRIMARY KEY (node_pk);


--
-- Name: api_keys uq_api_keys_token; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT uq_api_keys_token UNIQUE (token) INCLUDE (id, project_id, owner_user_id, is_enabled, rpm_limit, spend_limit_nanos, expires_at);


--
-- Name: provider_allowance_suspensions uq_provider_allowance_suspensions_window; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_suspensions
    ADD CONSTRAINT uq_provider_allowance_suspensions_window UNIQUE NULLS NOT DISTINCT (provider_id, model_id, effective_range WITHOUT OVERLAPS);


--
-- Name: provider_cost_plans uq_provider_cost_plans_window; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_cost_plans
    ADD CONSTRAINT uq_provider_cost_plans_window UNIQUE (provider_id, effective_range WITHOUT OVERLAPS);


--
-- Name: usage_rollups_15m usage_rollups_15m_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.usage_rollups_15m
    ADD CONSTRAINT usage_rollups_15m_pkey PRIMARY KEY (scope, identity, bucket_start);


--
-- Name: user_rpm_limits user_rpm_limits_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_rpm_limits
    ADD CONSTRAINT user_rpm_limits_pkey PRIMARY KEY (user_id);


--
-- Name: vendor_atomic_boundary_facts vendor_atomic_boundary_facts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_boundary_facts
    ADD CONSTRAINT vendor_atomic_boundary_facts_pkey PRIMARY KEY (node_id);


--
-- Name: vendor_atomic_cells vendor_atomic_cells_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_cells
    ADD CONSTRAINT vendor_atomic_cells_pkey PRIMARY KEY (vendor_id, provider_id, principal, admission_id, cell_key);


--
-- Name: vendor_atomic_checkpoint_cells vendor_atomic_checkpoint_cells_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_checkpoint_cells
    ADD CONSTRAINT vendor_atomic_checkpoint_cells_pkey PRIMARY KEY (principal, checkpoint_id, vendor_id, provider_id, cell_key);


--
-- Name: vendor_atomic_checkpoints vendor_atomic_checkpoints_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_checkpoints
    ADD CONSTRAINT vendor_atomic_checkpoints_pkey PRIMARY KEY (principal, checkpoint_id);


--
-- Name: vendor_atomic_journal_nodes vendor_atomic_journal_nodes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_journal_nodes
    ADD CONSTRAINT vendor_atomic_journal_nodes_pkey PRIMARY KEY (node_id);


--
-- Name: vendor_atomic_journal_pins vendor_atomic_journal_pins_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_journal_pins
    ADD CONSTRAINT vendor_atomic_journal_pins_pkey PRIMARY KEY (principal, admission_id, lease_id, node_id);


--
-- Name: vendor_atomic_leases vendor_atomic_leases_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_leases
    ADD CONSTRAINT vendor_atomic_leases_pkey PRIMARY KEY (principal, admission_id, lease_id);


--
-- Name: vendor_atomic_lineages vendor_atomic_lineages_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_lineages
    ADD CONSTRAINT vendor_atomic_lineages_pkey PRIMARY KEY (principal, admission_id);


--
-- Name: vendor_atomic_provider_fences vendor_atomic_provider_fences_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_provider_fences
    ADD CONSTRAINT vendor_atomic_provider_fences_pkey PRIMARY KEY (provider_id);


--
-- Name: vendor_plugin_catalogs vendor_plugin_catalogs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugin_catalogs
    ADD CONSTRAINT vendor_plugin_catalogs_pkey PRIMARY KEY (source_id, release_id);


--
-- Name: vendor_plugin_seen_digests vendor_plugin_seen_digests_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugin_seen_digests
    ADD CONSTRAINT vendor_plugin_seen_digests_pkey PRIMARY KEY (source_id, vendor_id, version);


--
-- Name: vendor_plugin_sources vendor_plugin_sources_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugin_sources
    ADD CONSTRAINT vendor_plugin_sources_pkey PRIMARY KEY (id);


--
-- Name: vendor_plugin_sources vendor_plugin_sources_repository_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugin_sources
    ADD CONSTRAINT vendor_plugin_sources_repository_id_key UNIQUE (repository_id);


--
-- Name: vendor_plugins vendor_plugins_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugins
    ADD CONSTRAINT vendor_plugins_pkey PRIMARY KEY (vendor_id);


--
-- Name: vendor_private_state vendor_private_state_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_private_state
    ADD CONSTRAINT vendor_private_state_pkey PRIMARY KEY (provider_id);


--
-- Name: web_providers web_providers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.web_providers
    ADD CONSTRAINT web_providers_pkey PRIMARY KEY (id);


--
-- Name: worker_credentials worker_credentials_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_credentials
    ADD CONSTRAINT worker_credentials_pkey PRIMARY KEY (key_id);


--
-- Name: worker_engine_spec_caches worker_engine_spec_caches_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_engine_spec_caches
    ADD CONSTRAINT worker_engine_spec_caches_pkey PRIMARY KEY (engine_id, engine_tag);


--
-- Name: worker_enrollment_tokens worker_enrollment_tokens_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_enrollment_tokens
    ADD CONSTRAINT worker_enrollment_tokens_pkey PRIMARY KEY (token_hash);


--
-- Name: worker_model_download_jobs worker_model_download_jobs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_model_download_jobs
    ADD CONSTRAINT worker_model_download_jobs_pkey PRIMARY KEY (id);


--
-- Name: worker_model_license_acceptances worker_model_license_acceptances_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_model_license_acceptances
    ADD CONSTRAINT worker_model_license_acceptances_pkey PRIMARY KEY (model_source_key, license_id);


--
-- Name: worker_models worker_models_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_models
    ADD CONSTRAINT worker_models_pkey PRIMARY KEY (worker_id, engine_id, model_id);


--
-- Name: worker_replica_routes worker_replica_routes_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_replica_routes
    ADD CONSTRAINT worker_replica_routes_pkey PRIMARY KEY (worker_id);


--
-- Name: worker_telemetry_buckets worker_telemetry_buckets_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets
    ADD CONSTRAINT worker_telemetry_buckets_pkey PRIMARY KEY (worker_id, bucket_start);


--
-- Name: worker_telemetry_buckets_p202612 worker_telemetry_buckets_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets_p202612
    ADD CONSTRAINT worker_telemetry_buckets_p202612_pkey PRIMARY KEY (worker_id, bucket_start);


--
-- Name: worker_telemetry_buckets_p202701 worker_telemetry_buckets_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets_p202701
    ADD CONSTRAINT worker_telemetry_buckets_p202701_pkey PRIMARY KEY (worker_id, bucket_start);


--
-- Name: worker_telemetry_buckets_p202702 worker_telemetry_buckets_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_buckets_p202702
    ADD CONSTRAINT worker_telemetry_buckets_p202702_pkey PRIMARY KEY (worker_id, bucket_start);


--
-- Name: worker_telemetry_gpu_buckets worker_telemetry_gpu_buckets_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets
    ADD CONSTRAINT worker_telemetry_gpu_buckets_pkey PRIMARY KEY (worker_id, bucket_start, device_id);


--
-- Name: worker_telemetry_gpu_buckets_p202612 worker_telemetry_gpu_buckets_p202612_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets_p202612
    ADD CONSTRAINT worker_telemetry_gpu_buckets_p202612_pkey PRIMARY KEY (worker_id, bucket_start, device_id);


--
-- Name: worker_telemetry_gpu_buckets_p202701 worker_telemetry_gpu_buckets_p202701_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets_p202701
    ADD CONSTRAINT worker_telemetry_gpu_buckets_p202701_pkey PRIMARY KEY (worker_id, bucket_start, device_id);


--
-- Name: worker_telemetry_gpu_buckets_p202702 worker_telemetry_gpu_buckets_p202702_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_telemetry_gpu_buckets_p202702
    ADD CONSTRAINT worker_telemetry_gpu_buckets_p202702_pkey PRIMARY KEY (worker_id, bucket_start, device_id);


--
-- Name: worker_transfer_grants worker_transfer_grants_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_transfer_grants
    ADD CONSTRAINT worker_transfer_grants_pkey PRIMARY KEY (token_hash);


--
-- Name: worker_transfer_grants worker_transfer_grants_upload_receipt_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_transfer_grants
    ADD CONSTRAINT worker_transfer_grants_upload_receipt_key UNIQUE (upload_receipt);


--
-- Name: workers workers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.workers
    ADD CONSTRAINT workers_pkey PRIMARY KEY (id);


--
-- Name: idx_audit_events_occurred_at_brin; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_audit_events_occurred_at_brin ON ONLY public.audit_events USING brin (occurred_at) WITH (pages_per_range='32', autosummarize='on');


--
-- Name: audit_events_p202612_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202612_occurred_at_idx ON public.audit_events_p202612 USING brin (occurred_at) WITH (pages_per_range='32', autosummarize='on');


--
-- Name: idx_audit_events_tenant_action_time; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_audit_events_tenant_action_time ON ONLY public.audit_events USING btree (tenant_id, action, occurred_at DESC);


--
-- Name: audit_events_p202612_tenant_id_action_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202612_tenant_id_action_occurred_at_idx ON public.audit_events_p202612 USING btree (tenant_id, action, occurred_at DESC);


--
-- Name: idx_audit_events_tenant_actor_time; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_audit_events_tenant_actor_time ON ONLY public.audit_events USING btree (tenant_id, actor_kind, actor_id, occurred_at DESC);


--
-- Name: audit_events_p202612_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202612_tenant_id_actor_kind_actor_id_occurred_idx ON public.audit_events_p202612 USING btree (tenant_id, actor_kind, actor_id, occurred_at DESC);


--
-- Name: idx_audit_events_tenant_project_time; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_audit_events_tenant_project_time ON ONLY public.audit_events USING btree (tenant_id, project_id, occurred_at DESC);


--
-- Name: audit_events_p202612_tenant_id_project_id_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202612_tenant_id_project_id_occurred_at_idx ON public.audit_events_p202612 USING btree (tenant_id, project_id, occurred_at DESC);


--
-- Name: idx_audit_events_tenant_target_time; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_audit_events_tenant_target_time ON ONLY public.audit_events USING btree (tenant_id, target_kind, target_id, occurred_at DESC);


--
-- Name: audit_events_p202612_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202612_tenant_id_target_kind_target_id_occurr_idx ON public.audit_events_p202612 USING btree (tenant_id, target_kind, target_id, occurred_at DESC);


--
-- Name: audit_events_p202701_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202701_occurred_at_idx ON public.audit_events_p202701 USING brin (occurred_at) WITH (pages_per_range='32', autosummarize='on');


--
-- Name: audit_events_p202701_tenant_id_action_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202701_tenant_id_action_occurred_at_idx ON public.audit_events_p202701 USING btree (tenant_id, action, occurred_at DESC);


--
-- Name: audit_events_p202701_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202701_tenant_id_actor_kind_actor_id_occurred_idx ON public.audit_events_p202701 USING btree (tenant_id, actor_kind, actor_id, occurred_at DESC);


--
-- Name: audit_events_p202701_tenant_id_project_id_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202701_tenant_id_project_id_occurred_at_idx ON public.audit_events_p202701 USING btree (tenant_id, project_id, occurred_at DESC);


--
-- Name: audit_events_p202701_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202701_tenant_id_target_kind_target_id_occurr_idx ON public.audit_events_p202701 USING btree (tenant_id, target_kind, target_id, occurred_at DESC);


--
-- Name: audit_events_p202702_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202702_occurred_at_idx ON public.audit_events_p202702 USING brin (occurred_at) WITH (pages_per_range='32', autosummarize='on');


--
-- Name: audit_events_p202702_tenant_id_action_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202702_tenant_id_action_occurred_at_idx ON public.audit_events_p202702 USING btree (tenant_id, action, occurred_at DESC);


--
-- Name: audit_events_p202702_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202702_tenant_id_actor_kind_actor_id_occurred_idx ON public.audit_events_p202702 USING btree (tenant_id, actor_kind, actor_id, occurred_at DESC);


--
-- Name: audit_events_p202702_tenant_id_project_id_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202702_tenant_id_project_id_occurred_at_idx ON public.audit_events_p202702 USING btree (tenant_id, project_id, occurred_at DESC);


--
-- Name: audit_events_p202702_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_p202702_tenant_id_target_kind_target_id_occurr_idx ON public.audit_events_p202702 USING btree (tenant_id, target_kind, target_id, occurred_at DESC);


--
-- Name: idx_billing_entries_api_key; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_billing_entries_api_key ON ONLY public.billing_entries USING btree (api_key_id, charged_at DESC) WHERE (api_key_id IS NOT NULL);


--
-- Name: billing_entries_p202612_api_key_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202612_api_key_id_charged_at_idx ON public.billing_entries_p202612 USING btree (api_key_id, charged_at DESC) WHERE (api_key_id IS NOT NULL);


--
-- Name: idx_billing_entries_owner_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_billing_entries_owner_user ON ONLY public.billing_entries USING btree (owner_user_id, charged_at DESC) WHERE (owner_user_id IS NOT NULL);


--
-- Name: billing_entries_p202612_owner_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202612_owner_user_id_charged_at_idx ON public.billing_entries_p202612 USING btree (owner_user_id, charged_at DESC) WHERE (owner_user_id IS NOT NULL);


--
-- Name: idx_billing_entries_project; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_billing_entries_project ON ONLY public.billing_entries USING btree (project_id, charged_at DESC) WHERE (project_id IS NOT NULL);


--
-- Name: billing_entries_p202612_project_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202612_project_id_charged_at_idx ON public.billing_entries_p202612 USING btree (project_id, charged_at DESC) WHERE (project_id IS NOT NULL);


--
-- Name: idx_billing_entries_end_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_billing_entries_end_user ON ONLY public.billing_entries USING btree (tenant_id, end_user_id, charged_at DESC) WHERE (end_user_id IS NOT NULL);


--
-- Name: billing_entries_p202612_tenant_id_end_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202612_tenant_id_end_user_id_charged_at_idx ON public.billing_entries_p202612 USING btree (tenant_id, end_user_id, charged_at DESC) WHERE (end_user_id IS NOT NULL);


--
-- Name: billing_entries_p202701_api_key_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202701_api_key_id_charged_at_idx ON public.billing_entries_p202701 USING btree (api_key_id, charged_at DESC) WHERE (api_key_id IS NOT NULL);


--
-- Name: billing_entries_p202701_owner_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202701_owner_user_id_charged_at_idx ON public.billing_entries_p202701 USING btree (owner_user_id, charged_at DESC) WHERE (owner_user_id IS NOT NULL);


--
-- Name: billing_entries_p202701_project_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202701_project_id_charged_at_idx ON public.billing_entries_p202701 USING btree (project_id, charged_at DESC) WHERE (project_id IS NOT NULL);


--
-- Name: billing_entries_p202701_tenant_id_end_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202701_tenant_id_end_user_id_charged_at_idx ON public.billing_entries_p202701 USING btree (tenant_id, end_user_id, charged_at DESC) WHERE (end_user_id IS NOT NULL);


--
-- Name: billing_entries_p202702_api_key_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202702_api_key_id_charged_at_idx ON public.billing_entries_p202702 USING btree (api_key_id, charged_at DESC) WHERE (api_key_id IS NOT NULL);


--
-- Name: billing_entries_p202702_owner_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202702_owner_user_id_charged_at_idx ON public.billing_entries_p202702 USING btree (owner_user_id, charged_at DESC) WHERE (owner_user_id IS NOT NULL);


--
-- Name: billing_entries_p202702_project_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202702_project_id_charged_at_idx ON public.billing_entries_p202702 USING btree (project_id, charged_at DESC) WHERE (project_id IS NOT NULL);


--
-- Name: billing_entries_p202702_tenant_id_end_user_id_charged_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX billing_entries_p202702_tenant_id_end_user_id_charged_at_idx ON public.billing_entries_p202702 USING btree (tenant_id, end_user_id, charged_at DESC) WHERE (end_user_id IS NOT NULL);


--
-- Name: idx_credential_mapping_reuses_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_credential_mapping_reuses_interaction ON ONLY public.credential_mapping_reuses USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20261229_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20261229_interaction_id_idx ON public.credential_mapping_reuses_p20261229 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20261230_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20261230_interaction_id_idx ON public.credential_mapping_reuses_p20261230 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20261231_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20261231_interaction_id_idx ON public.credential_mapping_reuses_p20261231 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270101_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270101_interaction_id_idx ON public.credential_mapping_reuses_p20270101 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270102_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270102_interaction_id_idx ON public.credential_mapping_reuses_p20270102 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270103_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270103_interaction_id_idx ON public.credential_mapping_reuses_p20270103 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270104_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270104_interaction_id_idx ON public.credential_mapping_reuses_p20270104 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270105_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270105_interaction_id_idx ON public.credential_mapping_reuses_p20270105 USING btree (interaction_id);


--
-- Name: credential_mapping_reuses_p20270106_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX credential_mapping_reuses_p20270106_interaction_id_idx ON public.credential_mapping_reuses_p20270106 USING btree (interaction_id);


--
-- Name: idx_history_search_interactions_tokens; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_interactions_tokens ON ONLY public.history_search_interactions USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p202612_principal_merged_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p202612_principal_merged_tokens_idx ON public.history_search_interactions_p20261229 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20261_principal_merged_tokens_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20261_principal_merged_tokens_idx1 ON public.history_search_interactions_p20261230 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20261_principal_merged_tokens_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20261_principal_merged_tokens_idx2 ON public.history_search_interactions_p20261231 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p202701_principal_merged_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p202701_principal_merged_tokens_idx ON public.history_search_interactions_p20270101 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20270_principal_merged_tokens_idx1 ON public.history_search_interactions_p20270102 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20270_principal_merged_tokens_idx2 ON public.history_search_interactions_p20270103 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20270_principal_merged_tokens_idx3 ON public.history_search_interactions_p20270104 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20270_principal_merged_tokens_idx4 ON public.history_search_interactions_p20270105 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p20270_principal_merged_tokens_idx5 ON public.history_search_interactions_p20270106 USING gin (principal, merged_tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: idx_history_search_interactions_scope; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_interactions_scope ON ONLY public.history_search_interactions USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx1 ON public.history_search_interactions_p20261230 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx2 ON public.history_search_interactions_p20261231 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx3 ON public.history_search_interactions_p20270101 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx4 ON public.history_search_interactions_p20270102 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx5 ON public.history_search_interactions_p20270103 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx6; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx6 ON public.history_search_interactions_p20270104 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx7; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx7 ON public.history_search_interactions_p20270105 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx8; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_a_idx8 ON public.history_search_interactions_p20270106 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: history_search_interactions_p_principal_root_id_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_interactions_p_principal_root_id_occurred_at_idx ON public.history_search_interactions_p20261229 USING btree (principal, root_id, occurred_at DESC, interaction_id);


--
-- Name: idx_history_search_segments_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_segments_interaction ON ONLY public.history_search_segments USING btree (interaction_id);


--
-- Name: history_search_segments_p20261229_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261229_interaction_id_idx ON public.history_search_segments_p20261229 USING btree (interaction_id);


--
-- Name: idx_history_search_segments_recent; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_segments_recent ON ONLY public.history_search_segments USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20261229_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261229_occurred_at_idx ON public.history_search_segments_p20261229 USING btree (occurred_at DESC);


--
-- Name: idx_history_search_segments_tokens; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_segments_tokens ON ONLY public.history_search_segments USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20261229_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261229_principal_tokens_idx ON public.history_search_segments_p20261229 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20261230_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261230_interaction_id_idx ON public.history_search_segments_p20261230 USING btree (interaction_id);


--
-- Name: history_search_segments_p20261230_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261230_occurred_at_idx ON public.history_search_segments_p20261230 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20261230_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261230_principal_tokens_idx ON public.history_search_segments_p20261230 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20261231_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261231_interaction_id_idx ON public.history_search_segments_p20261231 USING btree (interaction_id);


--
-- Name: history_search_segments_p20261231_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261231_occurred_at_idx ON public.history_search_segments_p20261231 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20261231_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20261231_principal_tokens_idx ON public.history_search_segments_p20261231 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: idx_history_search_segments_scope; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_search_segments_scope ON ONLY public.history_search_segments USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2026_principal_root_id_interactio_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2026_principal_root_id_interactio_idx1 ON public.history_search_segments_p20261230 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2026_principal_root_id_interactio_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2026_principal_root_id_interactio_idx2 ON public.history_search_segments_p20261231 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2026_principal_root_id_interaction_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2026_principal_root_id_interaction_idx ON public.history_search_segments_p20261229 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p20270101_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270101_interaction_id_idx ON public.history_search_segments_p20270101 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270101_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270101_occurred_at_idx ON public.history_search_segments_p20270101 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270101_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270101_principal_tokens_idx ON public.history_search_segments_p20270101 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20270102_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270102_interaction_id_idx ON public.history_search_segments_p20270102 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270102_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270102_occurred_at_idx ON public.history_search_segments_p20270102 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270102_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270102_principal_tokens_idx ON public.history_search_segments_p20270102 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20270103_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270103_interaction_id_idx ON public.history_search_segments_p20270103 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270103_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270103_occurred_at_idx ON public.history_search_segments_p20270103 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270103_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270103_principal_tokens_idx ON public.history_search_segments_p20270103 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20270104_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270104_interaction_id_idx ON public.history_search_segments_p20270104 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270104_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270104_occurred_at_idx ON public.history_search_segments_p20270104 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270104_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270104_principal_tokens_idx ON public.history_search_segments_p20270104 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20270105_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270105_interaction_id_idx ON public.history_search_segments_p20270105 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270105_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270105_occurred_at_idx ON public.history_search_segments_p20270105 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270105_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270105_principal_tokens_idx ON public.history_search_segments_p20270105 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p20270106_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270106_interaction_id_idx ON public.history_search_segments_p20270106 USING btree (interaction_id);


--
-- Name: history_search_segments_p20270106_occurred_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270106_occurred_at_idx ON public.history_search_segments_p20270106 USING btree (occurred_at DESC);


--
-- Name: history_search_segments_p20270106_principal_tokens_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p20270106_principal_tokens_idx ON public.history_search_segments_p20270106 USING gin (principal, tokens) WITH (fastupdate='on', gin_pending_list_limit='512');


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interactio_idx1 ON public.history_search_segments_p20270102 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interactio_idx2 ON public.history_search_segments_p20270103 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interactio_idx3 ON public.history_search_segments_p20270104 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interactio_idx4 ON public.history_search_segments_p20270105 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interactio_idx5 ON public.history_search_segments_p20270106 USING btree (principal, root_id, interaction_id);


--
-- Name: history_search_segments_p2027_principal_root_id_interaction_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX history_search_segments_p2027_principal_root_id_interaction_idx ON public.history_search_segments_p20270101 USING btree (principal, root_id, interaction_id);


--
-- Name: idx_admin_sessions_active_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_admin_sessions_active_expiry ON public.admin_sessions USING btree (expires_at) WHERE (NOT revoked);


--
-- Name: idx_allowance_refresh; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_allowance_refresh ON public.provider_allowance_latest USING btree (next_refresh_at, provider_id);


--
-- Name: idx_allowance_sample_history; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_allowance_sample_history ON ONLY public.provider_allowance_samples_v2 USING btree (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);


--
-- Name: idx_api_keys_owner_user_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_api_keys_owner_user_id ON public.api_keys USING btree (owner_user_id) WHERE (owner_user_id IS NOT NULL);


--
-- Name: idx_api_keys_project_name_lower; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_api_keys_project_name_lower ON public.api_keys USING btree (project_id, lower(btrim(name)));


--
-- Name: idx_artifact_derivatives_derivative; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_artifact_derivatives_derivative ON public.artifact_derivatives USING btree (derivative_artifact_id);


--
-- Name: idx_artifact_download_grants_hold; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_artifact_download_grants_hold ON public.artifact_download_grants USING btree (artifact_id, expires_at);


--
-- Name: idx_artifacts_content_digest; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_artifacts_content_digest ON public.artifacts USING btree (content_digest) WHERE (content_digest IS NOT NULL);


--
-- Name: idx_artifacts_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_artifacts_expiry ON public.artifacts USING btree (expires_at);


--
-- Name: idx_artifacts_principal_staging; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_artifacts_principal_staging ON public.artifacts USING btree (principal, staging_expires_at) WHERE (state = 'staging'::text);


--
-- Name: idx_cli_grants_active_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_cli_grants_active_expiry ON public.cli_grants USING btree (expires_at) WHERE (revoked_at IS NULL);


--
-- Name: idx_cli_grants_refresh; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_cli_grants_refresh ON public.cli_grants USING btree (refresh_hash) WHERE (refresh_hash IS NOT NULL);


--
-- Name: idx_contents_gc_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_contents_gc_candidate ON public.contents USING btree (gc_candidate_at, id) WHERE (gc_candidate_at IS NOT NULL);


--
-- Name: idx_credential_custom_rules_global_name_lower; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_credential_custom_rules_global_name_lower ON public.credential_custom_rules USING btree (lower(btrim(name))) WHERE (project_id IS NULL);


--
-- Name: idx_credential_custom_rules_project_name_lower; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_credential_custom_rules_project_name_lower ON public.credential_custom_rules USING btree (project_id, lower(btrim(name))) WHERE (project_id IS NOT NULL);


--
-- Name: idx_ephemeral_auth_flows_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_ephemeral_auth_flows_expires ON public.ephemeral_auth_flows USING btree (expires_at);


--
-- Name: idx_ephemeral_auth_flows_user_code; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_ephemeral_auth_flows_user_code ON public.ephemeral_auth_flows USING btree (user_code) WHERE ((user_code IS NOT NULL) AND (state = 'pending'::text));


--
-- Name: idx_history_marker_contents_content; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_marker_contents_content ON public.history_marker_contents USING btree (content_id);


--
-- Name: idx_history_markers_execution; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_markers_execution ON public.history_markers USING btree (execution_state, lease_expires_at, execution_deadline) WHERE (execution_state = ANY (ARRAY['pending'::text, 'running'::text]));


--
-- Name: idx_history_markers_gc_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_markers_gc_candidate ON public.history_markers USING btree (gc_candidate_at, reference) WHERE (gc_candidate_at IS NOT NULL);


--
-- Name: idx_history_markers_pending_until; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_markers_pending_until ON public.history_markers USING btree (pending_until) WHERE (pending_until IS NOT NULL);


--
-- Name: idx_history_markers_principal_reference; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_markers_principal_reference ON public.history_markers USING btree (principal, reference);


--
-- Name: idx_history_markers_published_at; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_history_markers_published_at ON public.history_markers USING btree (published_at) WHERE (published_at IS NOT NULL);


--
-- Name: idx_inference_runs_failed_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_failed_window ON ONLY public.inference_run_observations USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: idx_inference_runs_generation; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_generation ON ONLY public.inference_run_observations USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: idx_inference_runs_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_id ON ONLY public.inference_run_observations USING btree (id);


--
-- Name: idx_inference_runs_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_interaction ON ONLY public.inference_run_observations USING btree (interaction_id, started_at, id);


--
-- Name: idx_inference_runs_parent; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_parent ON ONLY public.inference_run_observations USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: idx_inference_runs_waiting_active; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_waiting_active ON ONLY public.inference_run_observations USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: idx_inference_runs_waiting_tools; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_inference_runs_waiting_tools ON ONLY public.inference_run_observations USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: idx_interaction_observations_activity; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_activity ON ONLY public.interaction_observations USING btree (last_active_at, id);


--
-- Name: idx_interaction_observations_filter; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_filter ON ONLY public.interaction_observations USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: idx_interaction_observations_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_id ON ONLY public.interaction_observations USING btree (id);


--
-- Name: idx_interaction_observations_owner_active; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_owner_active ON ONLY public.interaction_observations USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: idx_interaction_observations_parent; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_parent ON ONLY public.interaction_observations USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: idx_interaction_observations_principal_activity; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_principal_activity ON ONLY public.interaction_observations USING btree (principal, last_active_at DESC, id);


--
-- Name: idx_interaction_observations_project; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_project ON ONLY public.interaction_observations USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: idx_interaction_observations_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_interaction_observations_window ON ONLY public.interaction_observations USING btree (root_id, last_active_at DESC, id);


--
-- Name: idx_model_backends_model_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_backends_model_id ON public.model_backends USING btree (model_id);


--
-- Name: idx_model_backends_worker; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_backends_worker ON public.model_backends USING btree (worker_id, worker_engine_id, model) WHERE (worker_id IS NOT NULL);


--
-- Name: idx_model_changes_change_types; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_changes_change_types ON public.model_changes USING gin (change_types);


--
-- Name: idx_model_changes_order; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_changes_order ON public.model_changes USING btree (checked_at DESC, id DESC);


--
-- Name: idx_model_changes_provider_order; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_changes_provider_order ON public.model_changes USING btree (provider_id, checked_at DESC, id DESC);


--
-- Name: idx_model_changes_search_trgm; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_changes_search_trgm ON public.model_changes USING gin (search_text public.gin_trgm_ops);


--
-- Name: idx_model_rollups_15m_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_rollups_15m_window ON public.model_rollups_15m USING btree (filter_scope, model_kind, bucket_start);


--
-- Name: idx_model_turns_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_turns_interaction ON ONLY public.model_turn_observations USING btree (interaction_id, started_at, id);


--
-- Name: idx_model_turns_project; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_turns_project ON ONLY public.model_turn_observations USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: idx_model_turns_run_status; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_model_turns_run_status ON ONLY public.model_turn_observations USING btree (run_id, status);


--
-- Name: idx_native_compaction_sources_source; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compaction_sources_source ON public.native_compaction_sources USING btree (source_id);


--
-- Name: idx_native_compaction_states_fingerprint; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compaction_states_fingerprint ON public.native_compaction_states USING btree (principal, fingerprint);


--
-- Name: idx_native_compaction_states_identity; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compaction_states_identity ON public.native_compaction_states USING btree (principal, native_identity) WHERE (native_identity IS NOT NULL);


--
-- Name: idx_native_compactions_atomic_checkpoint; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compactions_atomic_checkpoint ON public.native_compactions USING btree (principal, atomic_checkpoint_id) WHERE (atomic_checkpoint_id IS NOT NULL);


--
-- Name: idx_native_compactions_confirmed_at; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compactions_confirmed_at ON public.native_compactions USING btree (confirmed_at) WHERE (confirmed_at IS NOT NULL);


--
-- Name: idx_native_compactions_gc_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compactions_gc_candidate ON public.native_compactions USING btree (gc_candidate_at, id) WHERE (gc_candidate_at IS NOT NULL);


--
-- Name: idx_native_compactions_generation; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compactions_generation ON public.native_compactions USING btree (source_generation_id) WHERE (source_generation_id IS NOT NULL);


--
-- Name: idx_native_compactions_pending_until; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_native_compactions_pending_until ON public.native_compactions USING btree (pending_until) WHERE (pending_until IS NOT NULL);


--
-- Name: idx_oauth_creds_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_oauth_creds_expires ON public.provider_oauth_credentials USING btree (expires_at) WHERE (expires_at IS NOT NULL);


--
-- Name: idx_oauth_creds_status; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_oauth_creds_status ON public.provider_oauth_credentials USING btree (status);


--
-- Name: idx_observation_ephemeral_refs_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_ephemeral_refs_expiry ON ONLY public.observation_ephemeral_refs USING btree (expires_at);


--
-- Name: idx_observation_ephemeral_refs_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_ephemeral_refs_interaction ON ONLY public.observation_ephemeral_refs USING btree (interaction_id);


--
-- Name: idx_observation_ephemeral_refs_run; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_ephemeral_refs_run ON ONLY public.observation_ephemeral_refs USING btree (run_id);


--
-- Name: idx_observation_event_contents_content; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_event_contents_content ON ONLY public.observation_event_contents USING btree (content_id);


--
-- Name: idx_observation_event_contents_tool; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_event_contents_tool ON ONLY public.observation_event_contents USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: idx_observation_event_keys_day; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_event_keys_day ON public.observation_event_keys USING btree (partition_day);


--
-- Name: idx_observation_events_commit_xid; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_commit_xid ON ONLY public.observation_events USING btree (commit_xid, sequence);


--
-- Name: idx_observation_events_context_kinds; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_context_kinds ON ONLY public.observation_events USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: idx_observation_events_credential_hit; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_credential_hit ON ONLY public.observation_events USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: idx_observation_events_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_interaction ON ONLY public.observation_events USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: idx_observation_events_operation; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_operation ON ONLY public.observation_events USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: idx_observation_events_rejection; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_rejection ON ONLY public.observation_events USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: idx_observation_events_run; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_run ON ONLY public.observation_events USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: idx_observation_events_tool; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_tool ON ONLY public.observation_events USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: idx_observation_events_visible; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_events_visible ON ONLY public.observation_events USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: idx_observation_member_active; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_member_active ON public.observation_member_index USING btree (last_active_at);


--
-- Name: idx_observation_member_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_member_id ON public.observation_member_index USING btree (id);


--
-- Name: idx_observation_member_root_day; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_member_root_day ON public.observation_member_index USING btree (root_id, partition_day);


--
-- Name: idx_observation_tail_source_index_hash; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_tail_source_index_hash ON public.observation_tail_source_index USING btree (principal, last_unit_hash, expires_at DESC);


--
-- Name: idx_observation_tail_sources_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_tail_sources_expiry ON ONLY public.observation_tail_sources USING btree (expires_at);


--
-- Name: idx_observation_tail_sources_hash; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_tail_sources_hash ON ONLY public.observation_tail_sources USING btree (principal, last_unit_hash);


--
-- Name: idx_observation_tail_sources_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_observation_tail_sources_interaction ON ONLY public.observation_tail_sources USING btree (interaction_id);


--
-- Name: idx_projects_single_default; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_projects_single_default ON public.projects USING btree (tenant_id) WHERE (is_default = true);


--
-- Name: idx_prompt_admissions_created; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_prompt_admissions_created ON public.prompt_admissions USING btree (created_at);


--
-- Name: idx_prompt_admissions_parent; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_prompt_admissions_parent ON public.prompt_admissions USING btree (parent_id) WHERE (parent_id IS NOT NULL);


--
-- Name: idx_prompt_admissions_prefix; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_prompt_admissions_prefix ON public.prompt_admissions USING btree (principal, controls_digest, history_count, prefix_digest);


--
-- Name: idx_provider_allowance_samples_item_time; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_provider_allowance_samples_item_time ON ONLY public.provider_allowance_samples USING btree (provider_id, allowance_key, sampled_at);


--
-- Name: idx_provider_cost_plans_effective; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_provider_cost_plans_effective ON public.provider_cost_plans USING btree (provider_id, effective_from);


--
-- Name: idx_provider_models_provider_name; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_provider_models_provider_name ON public.provider_models USING btree (provider_id, name);


--
-- Name: idx_provider_models_provider_state; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_provider_models_provider_state ON public.provider_models USING btree (provider_id, presence, lifecycle_status, selection_policy);


--
-- Name: idx_providers_name_lower; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_providers_name_lower ON public.providers USING btree (lower(btrim(name)));


--
-- Name: idx_public_tool_executions_expiry; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_public_tool_executions_expiry ON public.public_tool_executions USING btree (expires_at) WHERE (expires_at IS NOT NULL);


--
-- Name: idx_public_tool_executions_owner_active; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_public_tool_executions_owner_active ON public.public_tool_executions USING btree (owner_replica_id) WHERE (terminal_at IS NULL);


--
-- Name: idx_public_tool_executions_source; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_public_tool_executions_source ON public.public_tool_executions USING btree (source_run_id) WHERE (source_run_id IS NOT NULL);


--
-- Name: idx_rejected_requests_client_error_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_rejected_requests_client_error_window ON ONLY public.rejected_request_observations USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: idx_rejected_requests_project; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_rejected_requests_project ON ONLY public.rejected_request_observations USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: idx_rejected_requests_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_rejected_requests_window ON ONLY public.rejected_request_observations USING btree (occurred_at DESC, id);


--
-- Name: idx_replica_leases_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_replica_leases_expires ON public.replica_leases USING btree (expires_at);


--
-- Name: idx_reversible_redaction_mappings_gc_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_reversible_redaction_mappings_gc_candidate ON public.reversible_redaction_mappings USING btree (gc_candidate_at, reference) WHERE (gc_candidate_at IS NOT NULL);


--
-- Name: idx_reversible_redaction_mappings_last_detected; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_reversible_redaction_mappings_last_detected ON public.reversible_redaction_mappings USING btree (last_detected_at);


--
-- Name: idx_reversible_redaction_mappings_principal_pending; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_reversible_redaction_mappings_principal_pending ON public.reversible_redaction_mappings USING btree (principal, pending_until) WHERE (pending_until IS NOT NULL);


--
-- Name: idx_rpm_window_counters_window_start; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_rpm_window_counters_window_start ON public.rpm_window_counters USING btree (window_start);


--
-- Name: idx_spend_ledgers_next_reset; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_spend_ledgers_next_reset ON public.spend_ledgers USING btree (next_reset_at) WHERE (next_reset_at IS NOT NULL);


--
-- Name: idx_target_attempts_analytics; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_analytics ON ONLY public.target_attempt_observations USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: idx_target_attempts_interaction; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_interaction ON ONLY public.target_attempt_observations USING btree (interaction_id);


--
-- Name: idx_target_attempts_run_status; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_run_status ON ONLY public.target_attempt_observations USING btree (run_id, status);


--
-- Name: idx_target_attempts_turn; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_turn ON ONLY public.target_attempt_observations USING btree (model_turn_id, started_at, id);


--
-- Name: idx_target_attempts_upstream_error_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_upstream_error_window ON ONLY public.target_attempt_observations USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: idx_target_attempts_worker_started; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_target_attempts_worker_started ON ONLY public.target_attempt_observations USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: idx_tool_child_deliveries_marker; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_tool_child_deliveries_marker ON public.tool_child_deliveries USING btree (marker_reference);


--
-- Name: idx_turn_node_compactions_record; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_node_compactions_record ON public.turn_node_compactions USING btree (record_id);


--
-- Name: idx_turn_node_contents_content; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_node_contents_content ON public.turn_node_contents USING btree (content_id);


--
-- Name: idx_turn_node_markers_reference; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_node_markers_reference ON public.turn_node_markers USING btree (reference);


--
-- Name: idx_turn_node_redaction_mappings_reference; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_node_redaction_mappings_reference ON public.turn_node_redaction_mappings USING btree (reference);


--
-- Name: idx_turn_nodes_atomic_checkpoint; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_atomic_checkpoint ON public.turn_nodes USING btree (atomic_checkpoint_principal, atomic_checkpoint_id) WHERE (atomic_checkpoint_id IS NOT NULL);


--
-- Name: idx_turn_nodes_created_at; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_created_at ON public.turn_nodes USING btree (created_at, node_pk);


--
-- Name: idx_turn_nodes_gc_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_gc_candidate ON public.turn_nodes USING btree (gc_candidate_at, node_pk) WHERE (gc_candidate_at IS NOT NULL);


--
-- Name: idx_turn_nodes_parent; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_parent ON public.turn_nodes USING btree (parent_pk, scope_id, kind) WHERE (parent_pk IS NOT NULL);


--
-- Name: idx_turn_nodes_prefix; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_prefix ON public.turn_nodes USING btree (scope_id, kind, prefix_namespace, prefix_fingerprint, prefix_item_count DESC, prefix_completed_at DESC, id DESC) WHERE ((prefix_namespace IS NOT NULL) AND (NOT deleting));


--
-- Name: idx_turn_nodes_prefix_projection; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_prefix_projection ON public.turn_nodes USING btree (scope_id, kind, prefix_projection_version, prefix_controls_fingerprint, prefix_context_fingerprint, prefix_item_count DESC, prefix_completed_at DESC, id DESC) WHERE ((prefix_projection_version IS NOT NULL) AND (prefix_controls_fingerprint IS NOT NULL) AND (prefix_context_fingerprint IS NOT NULL) AND (NOT deleting));


--
-- Name: idx_turn_nodes_scope; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_turn_nodes_scope ON public.turn_nodes USING btree (scope_id);


--
-- Name: idx_usage_rollups_15m_end_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_usage_rollups_15m_end_user ON public.usage_rollups_15m USING btree (tenant_id, end_user_id, bucket_start) WHERE (end_user_id IS NOT NULL);


--
-- Name: idx_usage_rollups_15m_owner_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_usage_rollups_15m_owner_user ON public.usage_rollups_15m USING btree (owner_user_id, bucket_start) WHERE (owner_user_id IS NOT NULL);


--
-- Name: idx_usage_rollups_15m_window; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_usage_rollups_15m_window ON public.usage_rollups_15m USING btree (scope, bucket_start);


--
-- Name: idx_vendor_atomic_boundary_facts_candidate; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_vendor_atomic_boundary_facts_candidate ON public.vendor_atomic_boundary_facts USING btree (principal, vendor_id, provider_id, provider_fence, owner_admission_id, boundary_id);


--
-- Name: idx_vendor_atomic_boundary_facts_previous; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_boundary_facts_previous ON public.vendor_atomic_boundary_facts USING btree (previous_id) WHERE (previous_id IS NOT NULL);


--
-- Name: idx_vendor_atomic_cells_admission; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_cells_admission ON public.vendor_atomic_cells USING btree (principal, admission_id);


--
-- Name: idx_vendor_atomic_cells_journal_head; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_cells_journal_head ON public.vendor_atomic_cells USING btree (journal_head) WHERE (journal_head IS NOT NULL);


--
-- Name: idx_vendor_atomic_cells_provider; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_cells_provider ON public.vendor_atomic_cells USING btree (provider_id);


--
-- Name: idx_vendor_atomic_checkpoint_cells_journal_head; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_checkpoint_cells_journal_head ON public.vendor_atomic_checkpoint_cells USING btree (journal_head) WHERE (journal_head IS NOT NULL);


--
-- Name: idx_vendor_atomic_checkpoint_cells_provider; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_checkpoint_cells_provider ON public.vendor_atomic_checkpoint_cells USING btree (provider_id, vendor_id);


--
-- Name: idx_vendor_atomic_checkpoints_boundary_head; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_checkpoints_boundary_head ON public.vendor_atomic_checkpoints USING btree (boundary_head) WHERE (boundary_head IS NOT NULL);


--
-- Name: idx_vendor_atomic_checkpoints_created; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_checkpoints_created ON public.vendor_atomic_checkpoints USING btree (created_at);


--
-- Name: idx_vendor_atomic_journal_nodes_content; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_journal_nodes_content ON public.vendor_atomic_journal_nodes USING btree (content_id);


--
-- Name: idx_vendor_atomic_journal_nodes_previous; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_journal_nodes_previous ON public.vendor_atomic_journal_nodes USING btree (previous_id) WHERE (previous_id IS NOT NULL);


--
-- Name: idx_vendor_atomic_journal_pins_node; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_journal_pins_node ON public.vendor_atomic_journal_pins USING btree (node_id);


--
-- Name: idx_vendor_atomic_leases_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_leases_expires ON public.vendor_atomic_leases USING btree (expires_at);


--
-- Name: idx_vendor_atomic_lineages_boundary_head; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_lineages_boundary_head ON public.vendor_atomic_lineages USING btree (boundary_head) WHERE (boundary_head IS NOT NULL);


--
-- Name: idx_vendor_atomic_lineages_created; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_atomic_lineages_created ON public.vendor_atomic_lineages USING btree (created_at);


--
-- Name: idx_vendor_private_state_vendor; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_vendor_private_state_vendor ON public.vendor_private_state USING btree (vendor_id);


--
-- Name: idx_web_providers_name_lower; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_web_providers_name_lower ON public.web_providers USING btree (lower(btrim(name)));


--
-- Name: idx_worker_credentials_active_worker; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_worker_credentials_active_worker ON public.worker_credentials USING btree (worker_id) WHERE (status = 'active'::text);


--
-- Name: idx_worker_credentials_retiring_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_credentials_retiring_expires ON public.worker_credentials USING btree (expires_at) WHERE (status = 'retiring'::text);


--
-- Name: idx_worker_credentials_worker_status; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_credentials_worker_status ON public.worker_credentials USING btree (worker_id, status);


--
-- Name: idx_worker_download_jobs_active_model; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_worker_download_jobs_active_model ON public.worker_model_download_jobs USING btree (worker_id, engine_id, worker_model_id) WHERE (status = ANY (ARRAY['queued'::text, 'running'::text, 'paused'::text]));


--
-- Name: idx_worker_download_jobs_finished; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_download_jobs_finished ON public.worker_model_download_jobs USING btree (finished_at) WHERE (finished_at IS NOT NULL);


--
-- Name: idx_worker_download_jobs_worker_queue; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_download_jobs_worker_queue ON public.worker_model_download_jobs USING btree (worker_id, status, created_at);


--
-- Name: idx_worker_enrollment_tokens_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_enrollment_tokens_expires ON public.worker_enrollment_tokens USING btree (expires_at);


--
-- Name: idx_worker_enrollment_tokens_worker; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_enrollment_tokens_worker ON public.worker_enrollment_tokens USING btree (worker_id);


--
-- Name: idx_worker_models_engine_state; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_models_engine_state ON public.worker_models USING btree (engine_id, install_state);


--
-- Name: idx_worker_replica_routes_replica; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_replica_routes_replica ON public.worker_replica_routes USING btree (replica_id);


--
-- Name: idx_worker_telemetry_buckets_bucket_start; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_telemetry_buckets_bucket_start ON ONLY public.worker_telemetry_buckets USING btree (bucket_start);


--
-- Name: idx_worker_transfer_grants_ephemeral; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_transfer_grants_ephemeral ON public.worker_transfer_grants USING btree (ephemeral_key) WHERE (ephemeral_key IS NOT NULL);


--
-- Name: idx_worker_transfer_grants_expires; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_transfer_grants_expires ON public.worker_transfer_grants USING btree (expires_at);


--
-- Name: idx_worker_transfer_grants_task; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_worker_transfer_grants_task ON public.worker_transfer_grants USING btree (worker_id, task_id);


--
-- Name: idx_workers_admin_state; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_workers_admin_state ON public.workers USING btree (admin_state);


--
-- Name: idx_workers_singleton_sidecar; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_workers_singleton_sidecar ON public.workers USING btree (deployment_mode) WHERE (deployment_mode = 'managed_sidecar'::text);


--
-- Name: inference_run_observations_p20261229_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_generation_node_id_idx ON public.inference_run_observations_p20261229 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261229_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_id_idx ON public.inference_run_observations_p20261229 USING btree (id);


--
-- Name: inference_run_observations_p20261229_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_interaction_id_id_idx ON public.inference_run_observations_p20261229 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261229_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_last_active_at_idx ON public.inference_run_observations_p20261229 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261229_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_parent_run_id_idx ON public.inference_run_observations_p20261229 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261229_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261229_started_at_id_idx ON public.inference_run_observations_p20261229 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20261230_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_generation_node_id_idx ON public.inference_run_observations_p20261230 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261230_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_id_idx ON public.inference_run_observations_p20261230 USING btree (id);


--
-- Name: inference_run_observations_p20261230_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_interaction_id_id_idx ON public.inference_run_observations_p20261230 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261230_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_last_active_at_idx ON public.inference_run_observations_p20261230 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261230_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_parent_run_id_idx ON public.inference_run_observations_p20261230 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261230_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261230_started_at_id_idx ON public.inference_run_observations_p20261230 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20261231_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_generation_node_id_idx ON public.inference_run_observations_p20261231 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261231_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_id_idx ON public.inference_run_observations_p20261231 USING btree (id);


--
-- Name: inference_run_observations_p20261231_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_interaction_id_id_idx ON public.inference_run_observations_p20261231 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261231_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_last_active_at_idx ON public.inference_run_observations_p20261231 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20261231_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_parent_run_id_idx ON public.inference_run_observations_p20261231 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20261231_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20261231_started_at_id_idx ON public.inference_run_observations_p20261231 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270101_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_generation_node_id_idx ON public.inference_run_observations_p20270101 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270101_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_id_idx ON public.inference_run_observations_p20270101 USING btree (id);


--
-- Name: inference_run_observations_p20270101_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_interaction_id_id_idx ON public.inference_run_observations_p20270101 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270101_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_last_active_at_idx ON public.inference_run_observations_p20270101 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270101_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_parent_run_id_idx ON public.inference_run_observations_p20270101 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270101_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270101_started_at_id_idx ON public.inference_run_observations_p20270101 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270102_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_generation_node_id_idx ON public.inference_run_observations_p20270102 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270102_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_id_idx ON public.inference_run_observations_p20270102 USING btree (id);


--
-- Name: inference_run_observations_p20270102_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_interaction_id_id_idx ON public.inference_run_observations_p20270102 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270102_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_last_active_at_idx ON public.inference_run_observations_p20270102 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270102_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_parent_run_id_idx ON public.inference_run_observations_p20270102 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270102_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270102_started_at_id_idx ON public.inference_run_observations_p20270102 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270103_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_generation_node_id_idx ON public.inference_run_observations_p20270103 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270103_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_id_idx ON public.inference_run_observations_p20270103 USING btree (id);


--
-- Name: inference_run_observations_p20270103_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_interaction_id_id_idx ON public.inference_run_observations_p20270103 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270103_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_last_active_at_idx ON public.inference_run_observations_p20270103 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270103_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_parent_run_id_idx ON public.inference_run_observations_p20270103 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270103_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270103_started_at_id_idx ON public.inference_run_observations_p20270103 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270104_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_generation_node_id_idx ON public.inference_run_observations_p20270104 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270104_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_id_idx ON public.inference_run_observations_p20270104 USING btree (id);


--
-- Name: inference_run_observations_p20270104_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_interaction_id_id_idx ON public.inference_run_observations_p20270104 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270104_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_last_active_at_idx ON public.inference_run_observations_p20270104 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270104_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_parent_run_id_idx ON public.inference_run_observations_p20270104 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270104_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270104_started_at_id_idx ON public.inference_run_observations_p20270104 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270105_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_generation_node_id_idx ON public.inference_run_observations_p20270105 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270105_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_id_idx ON public.inference_run_observations_p20270105 USING btree (id);


--
-- Name: inference_run_observations_p20270105_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_interaction_id_id_idx ON public.inference_run_observations_p20270105 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270105_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_last_active_at_idx ON public.inference_run_observations_p20270105 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270105_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_parent_run_id_idx ON public.inference_run_observations_p20270105 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270105_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270105_started_at_id_idx ON public.inference_run_observations_p20270105 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20270106_generation_node_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_generation_node_id_idx ON public.inference_run_observations_p20270106 USING btree (generation_node_id) WHERE (generation_node_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270106_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_id_idx ON public.inference_run_observations_p20270106 USING btree (id);


--
-- Name: inference_run_observations_p20270106_interaction_id_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_interaction_id_id_idx ON public.inference_run_observations_p20270106 USING btree (interaction_id, id) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270106_last_active_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_last_active_at_idx ON public.inference_run_observations_p20270106 USING btree (last_active_at) WHERE (status = 'waiting_client'::text);


--
-- Name: inference_run_observations_p20270106_parent_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_parent_run_id_idx ON public.inference_run_observations_p20270106 USING btree (parent_run_id) WHERE (parent_run_id IS NOT NULL);


--
-- Name: inference_run_observations_p20270106_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20270106_started_at_id_idx ON public.inference_run_observations_p20270106 USING btree (started_at DESC, id) WHERE (status = 'failed'::text);


--
-- Name: inference_run_observations_p20_interaction_id_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p20_interaction_id_started_at_id_idx ON public.inference_run_observations_p20261229 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx1 ON public.inference_run_observations_p20261230 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx2 ON public.inference_run_observations_p20261231 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx3 ON public.inference_run_observations_p20270101 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx4 ON public.inference_run_observations_p20270102 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx5 ON public.inference_run_observations_p20270103 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx6; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx6 ON public.inference_run_observations_p20270104 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx7; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx7 ON public.inference_run_observations_p20270105 USING btree (interaction_id, started_at, id);


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx8; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX inference_run_observations_p2_interaction_id_started_at_id_idx8 ON public.inference_run_observations_p20270106 USING btree (interaction_id, started_at, id);


--
-- Name: interaction_observations_p20261229_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261229_id_idx ON public.interaction_observations_p20261229 USING btree (id);


--
-- Name: interaction_observations_p20261229_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261229_last_active_at_id_idx ON public.interaction_observations_p20261229 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20261229_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261229_owner_replica_id_idx ON public.interaction_observations_p20261229 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20261229_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261229_parent_interaction_id_idx ON public.interaction_observations_p20261229 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20261229_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261229_project_id_idx ON public.interaction_observations_p20261229 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p2026122_root_id_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2026122_root_id_last_active_at_id_idx ON public.interaction_observations_p20261229 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p20261230_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261230_id_idx ON public.interaction_observations_p20261230 USING btree (id);


--
-- Name: interaction_observations_p20261230_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261230_last_active_at_id_idx ON public.interaction_observations_p20261230 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20261230_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261230_owner_replica_id_idx ON public.interaction_observations_p20261230 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20261230_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261230_parent_interaction_id_idx ON public.interaction_observations_p20261230 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20261230_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261230_project_id_idx ON public.interaction_observations_p20261230 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20261231_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261231_id_idx ON public.interaction_observations_p20261231 USING btree (id);


--
-- Name: interaction_observations_p20261231_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261231_last_active_at_id_idx ON public.interaction_observations_p20261231 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20261231_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261231_owner_replica_id_idx ON public.interaction_observations_p20261231 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20261231_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261231_parent_interaction_id_idx ON public.interaction_observations_p20261231 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20261231_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261231_project_id_idx ON public.interaction_observations_p20261231 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p2026123_root_id_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2026123_root_id_last_active_at_id_idx ON public.interaction_observations_p20261230 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202612_root_id_last_active_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202612_root_id_last_active_at_id_idx1 ON public.interaction_observations_p20261231 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p20261_principal_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20261_principal_last_active_at_id_idx ON public.interaction_observations_p20261229 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2026_principal_last_active_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2026_principal_last_active_at_id_idx1 ON public.interaction_observations_p20261230 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2026_principal_last_active_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2026_principal_last_active_at_id_idx2 ON public.interaction_observations_p20261231 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p20270101_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270101_id_idx ON public.interaction_observations_p20270101 USING btree (id);


--
-- Name: interaction_observations_p20270101_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270101_last_active_at_id_idx ON public.interaction_observations_p20270101 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270101_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270101_owner_replica_id_idx ON public.interaction_observations_p20270101 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270101_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270101_parent_interaction_id_idx ON public.interaction_observations_p20270101 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270101_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270101_project_id_idx ON public.interaction_observations_p20270101 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20270102_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270102_id_idx ON public.interaction_observations_p20270102 USING btree (id);


--
-- Name: interaction_observations_p20270102_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270102_last_active_at_id_idx ON public.interaction_observations_p20270102 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270102_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270102_owner_replica_id_idx ON public.interaction_observations_p20270102 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270102_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270102_parent_interaction_id_idx ON public.interaction_observations_p20270102 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270102_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270102_project_id_idx ON public.interaction_observations_p20270102 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20270103_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270103_id_idx ON public.interaction_observations_p20270103 USING btree (id);


--
-- Name: interaction_observations_p20270103_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270103_last_active_at_id_idx ON public.interaction_observations_p20270103 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270103_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270103_owner_replica_id_idx ON public.interaction_observations_p20270103 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270103_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270103_parent_interaction_id_idx ON public.interaction_observations_p20270103 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270103_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270103_project_id_idx ON public.interaction_observations_p20270103 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20270104_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270104_id_idx ON public.interaction_observations_p20270104 USING btree (id);


--
-- Name: interaction_observations_p20270104_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270104_last_active_at_id_idx ON public.interaction_observations_p20270104 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270104_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270104_owner_replica_id_idx ON public.interaction_observations_p20270104 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270104_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270104_parent_interaction_id_idx ON public.interaction_observations_p20270104 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270104_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270104_project_id_idx ON public.interaction_observations_p20270104 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20270105_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270105_id_idx ON public.interaction_observations_p20270105 USING btree (id);


--
-- Name: interaction_observations_p20270105_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270105_last_active_at_id_idx ON public.interaction_observations_p20270105 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270105_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270105_owner_replica_id_idx ON public.interaction_observations_p20270105 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270105_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270105_parent_interaction_id_idx ON public.interaction_observations_p20270105 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270105_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270105_project_id_idx ON public.interaction_observations_p20270105 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p20270106_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270106_id_idx ON public.interaction_observations_p20270106 USING btree (id);


--
-- Name: interaction_observations_p20270106_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270106_last_active_at_id_idx ON public.interaction_observations_p20270106 USING btree (last_active_at, id);


--
-- Name: interaction_observations_p20270106_owner_replica_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270106_owner_replica_id_idx ON public.interaction_observations_p20270106 USING btree (owner_replica_id) WHERE ((owner_replica_id IS NOT NULL) AND (status = ANY (ARRAY['running'::text, 'waiting_client'::text])));


--
-- Name: interaction_observations_p20270106_parent_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270106_parent_interaction_id_idx ON public.interaction_observations_p20270106 USING btree (parent_interaction_id) WHERE (parent_interaction_id IS NOT NULL);


--
-- Name: interaction_observations_p20270106_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270106_project_id_idx ON public.interaction_observations_p20270106 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: interaction_observations_p2027010_root_id_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027010_root_id_last_active_at_id_idx ON public.interaction_observations_p20270101 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202701_root_id_last_active_at_id_idx1 ON public.interaction_observations_p20270102 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202701_root_id_last_active_at_id_idx2 ON public.interaction_observations_p20270103 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202701_root_id_last_active_at_id_idx3 ON public.interaction_observations_p20270104 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202701_root_id_last_active_at_id_idx4 ON public.interaction_observations_p20270105 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202701_root_id_last_active_at_id_idx5 ON public.interaction_observations_p20270106 USING btree (root_id, last_active_at DESC, id);


--
-- Name: interaction_observations_p20270_principal_last_active_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p20270_principal_last_active_at_id_idx ON public.interaction_observations_p20270101 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027_principal_last_active_at_id_idx1 ON public.interaction_observations_p20270102 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027_principal_last_active_at_id_idx2 ON public.interaction_observations_p20270103 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027_principal_last_active_at_id_idx3 ON public.interaction_observations_p20270104 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027_principal_last_active_at_id_idx4 ON public.interaction_observations_p20270105 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p2027_principal_last_active_at_id_idx5 ON public.interaction_observations_p20270106 USING btree (principal, last_active_at DESC, id);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx1 ON public.interaction_observations_p20261230 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx2 ON public.interaction_observations_p20261231 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx3 ON public.interaction_observations_p20270101 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx4 ON public.interaction_observations_p20270102 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx5 ON public.interaction_observations_p20270103 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx6; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx6 ON public.interaction_observations_p20270104 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx7; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx7 ON public.interaction_observations_p20270105 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx8; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_act_idx8 ON public.interaction_observations_p20270106 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: interaction_observations_p202_status_api_key_name_last_acti_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX interaction_observations_p202_status_api_key_name_last_acti_idx ON public.interaction_observations_p20261229 USING btree (status, api_key_name, last_active_at DESC);


--
-- Name: model_turn_observations_p20261229_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261229_project_id_idx ON public.model_turn_observations_p20261229 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20261229_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261229_run_id_status_idx ON public.model_turn_observations_p20261229 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20261230_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261230_project_id_idx ON public.model_turn_observations_p20261230 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20261230_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261230_run_id_status_idx ON public.model_turn_observations_p20261230 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20261231_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261231_project_id_idx ON public.model_turn_observations_p20261231 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20261231_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261231_run_id_status_idx ON public.model_turn_observations_p20261231 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20261_interaction_id_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20261_interaction_id_started_at_id_idx ON public.model_turn_observations_p20261229 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2026_interaction_id_started_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2026_interaction_id_started_at_id_idx1 ON public.model_turn_observations_p20261230 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2026_interaction_id_started_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2026_interaction_id_started_at_id_idx2 ON public.model_turn_observations_p20261231 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p20270101_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270101_project_id_idx ON public.model_turn_observations_p20270101 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270101_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270101_run_id_status_idx ON public.model_turn_observations_p20270101 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270102_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270102_project_id_idx ON public.model_turn_observations_p20270102 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270102_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270102_run_id_status_idx ON public.model_turn_observations_p20270102 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270103_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270103_project_id_idx ON public.model_turn_observations_p20270103 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270103_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270103_run_id_status_idx ON public.model_turn_observations_p20270103 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270104_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270104_project_id_idx ON public.model_turn_observations_p20270104 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270104_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270104_run_id_status_idx ON public.model_turn_observations_p20270104 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270105_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270105_project_id_idx ON public.model_turn_observations_p20270105 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270105_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270105_run_id_status_idx ON public.model_turn_observations_p20270105 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270106_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270106_project_id_idx ON public.model_turn_observations_p20270106 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: model_turn_observations_p20270106_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270106_run_id_status_idx ON public.model_turn_observations_p20270106 USING btree (run_id, status);


--
-- Name: model_turn_observations_p20270_interaction_id_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p20270_interaction_id_started_at_id_idx ON public.model_turn_observations_p20270101 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2027_interaction_id_started_at_id_idx1 ON public.model_turn_observations_p20270102 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2027_interaction_id_started_at_id_idx2 ON public.model_turn_observations_p20270103 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2027_interaction_id_started_at_id_idx3 ON public.model_turn_observations_p20270104 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2027_interaction_id_started_at_id_idx4 ON public.model_turn_observations_p20270105 USING btree (interaction_id, started_at, id);


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX model_turn_observations_p2027_interaction_id_started_at_id_idx5 ON public.model_turn_observations_p20270106 USING btree (interaction_id, started_at, id);


--
-- Name: observation_ephemeral_refs_p20261229_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261229_expires_at_idx ON public.observation_ephemeral_refs_p20261229 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20261229_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261229_interaction_id_idx ON public.observation_ephemeral_refs_p20261229 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20261229_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261229_run_id_idx ON public.observation_ephemeral_refs_p20261229 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20261230_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261230_expires_at_idx ON public.observation_ephemeral_refs_p20261230 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20261230_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261230_interaction_id_idx ON public.observation_ephemeral_refs_p20261230 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20261230_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261230_run_id_idx ON public.observation_ephemeral_refs_p20261230 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20261231_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261231_expires_at_idx ON public.observation_ephemeral_refs_p20261231 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20261231_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261231_interaction_id_idx ON public.observation_ephemeral_refs_p20261231 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20261231_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20261231_run_id_idx ON public.observation_ephemeral_refs_p20261231 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270101_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270101_expires_at_idx ON public.observation_ephemeral_refs_p20270101 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270101_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270101_interaction_id_idx ON public.observation_ephemeral_refs_p20270101 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270101_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270101_run_id_idx ON public.observation_ephemeral_refs_p20270101 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270102_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270102_expires_at_idx ON public.observation_ephemeral_refs_p20270102 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270102_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270102_interaction_id_idx ON public.observation_ephemeral_refs_p20270102 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270102_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270102_run_id_idx ON public.observation_ephemeral_refs_p20270102 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270103_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270103_expires_at_idx ON public.observation_ephemeral_refs_p20270103 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270103_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270103_interaction_id_idx ON public.observation_ephemeral_refs_p20270103 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270103_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270103_run_id_idx ON public.observation_ephemeral_refs_p20270103 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270104_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270104_expires_at_idx ON public.observation_ephemeral_refs_p20270104 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270104_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270104_interaction_id_idx ON public.observation_ephemeral_refs_p20270104 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270104_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270104_run_id_idx ON public.observation_ephemeral_refs_p20270104 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270105_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270105_expires_at_idx ON public.observation_ephemeral_refs_p20270105 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270105_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270105_interaction_id_idx ON public.observation_ephemeral_refs_p20270105 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270105_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270105_run_id_idx ON public.observation_ephemeral_refs_p20270105 USING btree (run_id);


--
-- Name: observation_ephemeral_refs_p20270106_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270106_expires_at_idx ON public.observation_ephemeral_refs_p20270106 USING btree (expires_at);


--
-- Name: observation_ephemeral_refs_p20270106_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270106_interaction_id_idx ON public.observation_ephemeral_refs_p20270106 USING btree (interaction_id);


--
-- Name: observation_ephemeral_refs_p20270106_run_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_ephemeral_refs_p20270106_run_id_idx ON public.observation_ephemeral_refs_p20270106 USING btree (run_id);


--
-- Name: observation_event_contents_p20261229_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261229_content_id_idx ON public.observation_event_contents_p20261229 USING btree (content_id);


--
-- Name: observation_event_contents_p20261229_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261229_tool_id_sequence_idx ON public.observation_event_contents_p20261229 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20261230_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261230_content_id_idx ON public.observation_event_contents_p20261230 USING btree (content_id);


--
-- Name: observation_event_contents_p20261230_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261230_tool_id_sequence_idx ON public.observation_event_contents_p20261230 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20261231_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261231_content_id_idx ON public.observation_event_contents_p20261231 USING btree (content_id);


--
-- Name: observation_event_contents_p20261231_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20261231_tool_id_sequence_idx ON public.observation_event_contents_p20261231 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270101_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270101_content_id_idx ON public.observation_event_contents_p20270101 USING btree (content_id);


--
-- Name: observation_event_contents_p20270101_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270101_tool_id_sequence_idx ON public.observation_event_contents_p20270101 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270102_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270102_content_id_idx ON public.observation_event_contents_p20270102 USING btree (content_id);


--
-- Name: observation_event_contents_p20270102_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270102_tool_id_sequence_idx ON public.observation_event_contents_p20270102 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270103_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270103_content_id_idx ON public.observation_event_contents_p20270103 USING btree (content_id);


--
-- Name: observation_event_contents_p20270103_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270103_tool_id_sequence_idx ON public.observation_event_contents_p20270103 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270104_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270104_content_id_idx ON public.observation_event_contents_p20270104 USING btree (content_id);


--
-- Name: observation_event_contents_p20270104_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270104_tool_id_sequence_idx ON public.observation_event_contents_p20270104 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270105_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270105_content_id_idx ON public.observation_event_contents_p20270105 USING btree (content_id);


--
-- Name: observation_event_contents_p20270105_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270105_tool_id_sequence_idx ON public.observation_event_contents_p20270105 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_event_contents_p20270106_content_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270106_content_id_idx ON public.observation_event_contents_p20270106 USING btree (content_id);


--
-- Name: observation_event_contents_p20270106_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_event_contents_p20270106_tool_id_sequence_idx ON public.observation_event_contents_p20270106 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20261229_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_commit_xid_sequence_idx ON public.observation_events_p20261229 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_interaction_id_sequence_idx ON public.observation_events_p20261229 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_interaction_id_sequence_idx1 ON public.observation_events_p20261229 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_interaction_id_sequence_idx2 ON public.observation_events_p20261229 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20261229_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_operation_id_sequence_idx ON public.observation_events_p20261229 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20261229_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_rejection_id_sequence_idx ON public.observation_events_p20261229 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20261229_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_run_id_sequence_idx ON public.observation_events_p20261229 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20261229_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_sequence_idx ON public.observation_events_p20261229 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20261229_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261229_tool_id_sequence_idx ON public.observation_events_p20261229 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20261230_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_commit_xid_sequence_idx ON public.observation_events_p20261230 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_interaction_id_sequence_idx ON public.observation_events_p20261230 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_interaction_id_sequence_idx1 ON public.observation_events_p20261230 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_interaction_id_sequence_idx2 ON public.observation_events_p20261230 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20261230_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_operation_id_sequence_idx ON public.observation_events_p20261230 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20261230_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_rejection_id_sequence_idx ON public.observation_events_p20261230 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20261230_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_run_id_sequence_idx ON public.observation_events_p20261230 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20261230_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_sequence_idx ON public.observation_events_p20261230 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20261230_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261230_tool_id_sequence_idx ON public.observation_events_p20261230 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20261231_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_commit_xid_sequence_idx ON public.observation_events_p20261231 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_interaction_id_sequence_idx ON public.observation_events_p20261231 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_interaction_id_sequence_idx1 ON public.observation_events_p20261231 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_interaction_id_sequence_idx2 ON public.observation_events_p20261231 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20261231_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_operation_id_sequence_idx ON public.observation_events_p20261231 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20261231_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_rejection_id_sequence_idx ON public.observation_events_p20261231 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20261231_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_run_id_sequence_idx ON public.observation_events_p20261231 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20261231_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_sequence_idx ON public.observation_events_p20261231 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20261231_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20261231_tool_id_sequence_idx ON public.observation_events_p20261231 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270101_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_commit_xid_sequence_idx ON public.observation_events_p20270101 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_interaction_id_sequence_idx ON public.observation_events_p20270101 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_interaction_id_sequence_idx1 ON public.observation_events_p20270101 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_interaction_id_sequence_idx2 ON public.observation_events_p20270101 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270101_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_operation_id_sequence_idx ON public.observation_events_p20270101 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270101_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_rejection_id_sequence_idx ON public.observation_events_p20270101 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270101_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_run_id_sequence_idx ON public.observation_events_p20270101 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270101_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_sequence_idx ON public.observation_events_p20270101 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270101_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270101_tool_id_sequence_idx ON public.observation_events_p20270101 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270102_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_commit_xid_sequence_idx ON public.observation_events_p20270102 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_interaction_id_sequence_idx ON public.observation_events_p20270102 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_interaction_id_sequence_idx1 ON public.observation_events_p20270102 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_interaction_id_sequence_idx2 ON public.observation_events_p20270102 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270102_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_operation_id_sequence_idx ON public.observation_events_p20270102 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270102_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_rejection_id_sequence_idx ON public.observation_events_p20270102 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270102_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_run_id_sequence_idx ON public.observation_events_p20270102 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270102_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_sequence_idx ON public.observation_events_p20270102 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270102_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270102_tool_id_sequence_idx ON public.observation_events_p20270102 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270103_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_commit_xid_sequence_idx ON public.observation_events_p20270103 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_interaction_id_sequence_idx ON public.observation_events_p20270103 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_interaction_id_sequence_idx1 ON public.observation_events_p20270103 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_interaction_id_sequence_idx2 ON public.observation_events_p20270103 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270103_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_operation_id_sequence_idx ON public.observation_events_p20270103 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270103_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_rejection_id_sequence_idx ON public.observation_events_p20270103 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270103_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_run_id_sequence_idx ON public.observation_events_p20270103 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270103_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_sequence_idx ON public.observation_events_p20270103 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270103_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270103_tool_id_sequence_idx ON public.observation_events_p20270103 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270104_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_commit_xid_sequence_idx ON public.observation_events_p20270104 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_interaction_id_sequence_idx ON public.observation_events_p20270104 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_interaction_id_sequence_idx1 ON public.observation_events_p20270104 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_interaction_id_sequence_idx2 ON public.observation_events_p20270104 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270104_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_operation_id_sequence_idx ON public.observation_events_p20270104 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270104_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_rejection_id_sequence_idx ON public.observation_events_p20270104 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270104_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_run_id_sequence_idx ON public.observation_events_p20270104 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270104_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_sequence_idx ON public.observation_events_p20270104 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270104_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270104_tool_id_sequence_idx ON public.observation_events_p20270104 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270105_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_commit_xid_sequence_idx ON public.observation_events_p20270105 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_interaction_id_sequence_idx ON public.observation_events_p20270105 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_interaction_id_sequence_idx1 ON public.observation_events_p20270105 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_interaction_id_sequence_idx2 ON public.observation_events_p20270105 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270105_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_operation_id_sequence_idx ON public.observation_events_p20270105 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270105_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_rejection_id_sequence_idx ON public.observation_events_p20270105 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270105_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_run_id_sequence_idx ON public.observation_events_p20270105 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270105_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_sequence_idx ON public.observation_events_p20270105 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270105_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270105_tool_id_sequence_idx ON public.observation_events_p20270105 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_events_p20270106_commit_xid_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_commit_xid_sequence_idx ON public.observation_events_p20270106 USING btree (commit_xid, sequence);


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_interaction_id_sequence_idx ON public.observation_events_p20270106 USING btree (interaction_id, sequence) WHERE (interaction_id IS NOT NULL);


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_interaction_id_sequence_idx1 ON public.observation_events_p20270106 USING btree (interaction_id, sequence) WHERE (kind = ANY (ARRAY['compaction_operation'::text, 'native_compaction_associated'::text, 'retained_tail_associated'::text]));


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_interaction_id_sequence_idx2 ON public.observation_events_p20270106 USING btree (interaction_id, sequence) WHERE ((kind = 'client_visible_content'::text) AND (item_ordinal IS NOT NULL));


--
-- Name: observation_events_p20270106_operation_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_operation_id_sequence_idx ON public.observation_events_p20270106 USING btree (operation_id, sequence) WHERE (operation_id IS NOT NULL);


--
-- Name: observation_events_p20270106_rejection_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_rejection_id_sequence_idx ON public.observation_events_p20270106 USING btree (rejection_id, sequence) WHERE (rejection_id IS NOT NULL);


--
-- Name: observation_events_p20270106_run_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_run_id_sequence_idx ON public.observation_events_p20270106 USING btree (run_id, sequence) WHERE (run_id IS NOT NULL);


--
-- Name: observation_events_p20270106_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_sequence_idx ON public.observation_events_p20270106 USING btree (sequence DESC) WHERE (kind = 'credential_mappings_created'::text);


--
-- Name: observation_events_p20270106_tool_id_sequence_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_events_p20270106_tool_id_sequence_idx ON public.observation_events_p20270106 USING btree (tool_id, sequence) WHERE (tool_id IS NOT NULL);


--
-- Name: observation_tail_sources_p20261229_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261229_expires_at_idx ON public.observation_tail_sources_p20261229 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20261229_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261229_interaction_id_idx ON public.observation_tail_sources_p20261229 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20261229_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261229_principal_last_unit_hash_idx ON public.observation_tail_sources_p20261229 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20261230_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261230_expires_at_idx ON public.observation_tail_sources_p20261230 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20261230_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261230_interaction_id_idx ON public.observation_tail_sources_p20261230 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20261230_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261230_principal_last_unit_hash_idx ON public.observation_tail_sources_p20261230 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20261231_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261231_expires_at_idx ON public.observation_tail_sources_p20261231 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20261231_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261231_interaction_id_idx ON public.observation_tail_sources_p20261231 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20261231_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20261231_principal_last_unit_hash_idx ON public.observation_tail_sources_p20261231 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270101_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270101_expires_at_idx ON public.observation_tail_sources_p20270101 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270101_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270101_interaction_id_idx ON public.observation_tail_sources_p20270101 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270101_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270101_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270101 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270102_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270102_expires_at_idx ON public.observation_tail_sources_p20270102 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270102_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270102_interaction_id_idx ON public.observation_tail_sources_p20270102 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270102_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270102_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270102 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270103_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270103_expires_at_idx ON public.observation_tail_sources_p20270103 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270103_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270103_interaction_id_idx ON public.observation_tail_sources_p20270103 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270103_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270103_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270103 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270104_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270104_expires_at_idx ON public.observation_tail_sources_p20270104 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270104_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270104_interaction_id_idx ON public.observation_tail_sources_p20270104 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270104_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270104_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270104 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270105_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270105_expires_at_idx ON public.observation_tail_sources_p20270105 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270105_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270105_interaction_id_idx ON public.observation_tail_sources_p20270105 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270105_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270105_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270105 USING btree (principal, last_unit_hash);


--
-- Name: observation_tail_sources_p20270106_expires_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270106_expires_at_idx ON public.observation_tail_sources_p20270106 USING btree (expires_at);


--
-- Name: observation_tail_sources_p20270106_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270106_interaction_id_idx ON public.observation_tail_sources_p20270106 USING btree (interaction_id);


--
-- Name: observation_tail_sources_p20270106_principal_last_unit_hash_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX observation_tail_sources_p20270106_principal_last_unit_hash_idx ON public.observation_tail_sources_p20270106 USING btree (principal, last_unit_hash);


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sa_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_p2_provider_id_allowance_key_sa_idx1 ON public.provider_allowance_samples_p202701 USING btree (provider_id, allowance_key, sampled_at);


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sa_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_p2_provider_id_allowance_key_sa_idx2 ON public.provider_allowance_samples_p202702 USING btree (provider_id, allowance_key, sampled_at);


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sam_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_p2_provider_id_allowance_key_sam_idx ON public.provider_allowance_samples_p202612 USING btree (provider_id, allowance_key, sampled_at);


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity__idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_v2_provider_id_account_identity__idx ON public.provider_allowance_samples_v2_p202611 USING btree (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_v2_provider_id_account_identity_idx1 ON public.provider_allowance_samples_v2_p202612 USING btree (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_v2_provider_id_account_identity_idx2 ON public.provider_allowance_samples_v2_p202701 USING btree (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX provider_allowance_samples_v2_provider_id_account_identity_idx3 ON public.provider_allowance_samples_v2_p202702 USING btree (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);


--
-- Name: rejected_request_observations_p20261229_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261229_coalesce_id_idx ON public.rejected_request_observations_p20261229 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20261229_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261229_occurred_at_id_idx ON public.rejected_request_observations_p20261229 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20261229_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261229_project_id_idx ON public.rejected_request_observations_p20261229 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20261230_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261230_coalesce_id_idx ON public.rejected_request_observations_p20261230 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20261230_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261230_occurred_at_id_idx ON public.rejected_request_observations_p20261230 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20261230_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261230_project_id_idx ON public.rejected_request_observations_p20261230 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20261231_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261231_coalesce_id_idx ON public.rejected_request_observations_p20261231 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20261231_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261231_occurred_at_id_idx ON public.rejected_request_observations_p20261231 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20261231_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20261231_project_id_idx ON public.rejected_request_observations_p20261231 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270101_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270101_coalesce_id_idx ON public.rejected_request_observations_p20270101 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270101_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270101_occurred_at_id_idx ON public.rejected_request_observations_p20270101 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270101_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270101_project_id_idx ON public.rejected_request_observations_p20270101 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270102_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270102_coalesce_id_idx ON public.rejected_request_observations_p20270102 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270102_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270102_occurred_at_id_idx ON public.rejected_request_observations_p20270102 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270102_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270102_project_id_idx ON public.rejected_request_observations_p20270102 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270103_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270103_coalesce_id_idx ON public.rejected_request_observations_p20270103 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270103_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270103_occurred_at_id_idx ON public.rejected_request_observations_p20270103 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270103_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270103_project_id_idx ON public.rejected_request_observations_p20270103 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270104_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270104_coalesce_id_idx ON public.rejected_request_observations_p20270104 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270104_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270104_occurred_at_id_idx ON public.rejected_request_observations_p20270104 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270104_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270104_project_id_idx ON public.rejected_request_observations_p20270104 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270105_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270105_coalesce_id_idx ON public.rejected_request_observations_p20270105 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270105_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270105_occurred_at_id_idx ON public.rejected_request_observations_p20270105 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270105_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270105_project_id_idx ON public.rejected_request_observations_p20270105 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: rejected_request_observations_p20270106_coalesce_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270106_coalesce_id_idx ON public.rejected_request_observations_p20270106 USING btree (COALESCE(started_at, occurred_at) DESC, id) WHERE ((status_code <> 499) AND (code <> ALL (ARRAY['request_aborted'::text, 'cancelled'::text, 'client_disconnected'::text])));


--
-- Name: rejected_request_observations_p20270106_occurred_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270106_occurred_at_id_idx ON public.rejected_request_observations_p20270106 USING btree (occurred_at DESC, id);


--
-- Name: rejected_request_observations_p20270106_project_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX rejected_request_observations_p20270106_project_id_idx ON public.rejected_request_observations_p20270106 USING btree (project_id) WHERE (project_id IS NOT NULL);


--
-- Name: target_attempt_observations_p20261229_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261229_interaction_id_idx ON public.target_attempt_observations_p20261229 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20261229_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261229_run_id_status_idx ON public.target_attempt_observations_p20261229 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20261229_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261229_started_at_id_idx ON public.target_attempt_observations_p20261229 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20261229_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261229_worker_id_started_at_idx ON public.target_attempt_observations_p20261229 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20261230_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261230_interaction_id_idx ON public.target_attempt_observations_p20261230 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20261230_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261230_run_id_status_idx ON public.target_attempt_observations_p20261230 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20261230_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261230_started_at_id_idx ON public.target_attempt_observations_p20261230 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20261230_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261230_worker_id_started_at_idx ON public.target_attempt_observations_p20261230 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20261231_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261231_interaction_id_idx ON public.target_attempt_observations_p20261231 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20261231_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261231_run_id_status_idx ON public.target_attempt_observations_p20261231 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20261231_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261231_started_at_id_idx ON public.target_attempt_observations_p20261231 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20261231_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20261231_worker_id_started_at_idx ON public.target_attempt_observations_p20261231 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270101_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270101_interaction_id_idx ON public.target_attempt_observations_p20270101 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270101_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270101_run_id_status_idx ON public.target_attempt_observations_p20270101 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270101_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270101_started_at_id_idx ON public.target_attempt_observations_p20270101 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270101_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270101_worker_id_started_at_idx ON public.target_attempt_observations_p20270101 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270102_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270102_interaction_id_idx ON public.target_attempt_observations_p20270102 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270102_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270102_run_id_status_idx ON public.target_attempt_observations_p20270102 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270102_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270102_started_at_id_idx ON public.target_attempt_observations_p20270102 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270102_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270102_worker_id_started_at_idx ON public.target_attempt_observations_p20270102 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270103_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270103_interaction_id_idx ON public.target_attempt_observations_p20270103 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270103_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270103_run_id_status_idx ON public.target_attempt_observations_p20270103 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270103_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270103_started_at_id_idx ON public.target_attempt_observations_p20270103 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270103_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270103_worker_id_started_at_idx ON public.target_attempt_observations_p20270103 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270104_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270104_interaction_id_idx ON public.target_attempt_observations_p20270104 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270104_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270104_run_id_status_idx ON public.target_attempt_observations_p20270104 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270104_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270104_started_at_id_idx ON public.target_attempt_observations_p20270104 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270104_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270104_worker_id_started_at_idx ON public.target_attempt_observations_p20270104 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270105_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270105_interaction_id_idx ON public.target_attempt_observations_p20270105 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270105_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270105_run_id_status_idx ON public.target_attempt_observations_p20270105 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270105_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270105_started_at_id_idx ON public.target_attempt_observations_p20270105 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270105_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270105_worker_id_started_at_idx ON public.target_attempt_observations_p20270105 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20270106_interaction_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270106_interaction_id_idx ON public.target_attempt_observations_p20270106 USING btree (interaction_id);


--
-- Name: target_attempt_observations_p20270106_run_id_status_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270106_run_id_status_idx ON public.target_attempt_observations_p20270106 USING btree (run_id, status);


--
-- Name: target_attempt_observations_p20270106_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270106_started_at_id_idx ON public.target_attempt_observations_p20270106 USING btree (started_at DESC, id) WHERE ((status = 'failed'::text) AND (error_source = 'upstream'::text));


--
-- Name: target_attempt_observations_p20270106_worker_id_started_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20270106_worker_id_started_at_idx ON public.target_attempt_observations_p20270106 USING btree (worker_id, started_at DESC) WHERE (backend_kind = 'worker'::text);


--
-- Name: target_attempt_observations_p20_model_turn_id_started_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p20_model_turn_id_started_at_id_idx ON public.target_attempt_observations_p20261229 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx1 ON public.target_attempt_observations_p20261230 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx2 ON public.target_attempt_observations_p20261231 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx3 ON public.target_attempt_observations_p20270101 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx4 ON public.target_attempt_observations_p20270102 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx5 ON public.target_attempt_observations_p20270103 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx6; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx6 ON public.target_attempt_observations_p20270104 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx7; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx7 ON public.target_attempt_observations_p20270105 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx8; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p2_model_turn_id_started_at_id_idx8 ON public.target_attempt_observations_p20270106 USING btree (model_turn_id, started_at, id);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx1; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx1 ON public.target_attempt_observations_p20261230 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx2; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx2 ON public.target_attempt_observations_p20261231 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx3; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx3 ON public.target_attempt_observations_p20270101 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx4; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx4 ON public.target_attempt_observations_p20270102 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx5; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx5 ON public.target_attempt_observations_p20270103 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx6; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx6 ON public.target_attempt_observations_p20270104 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx7; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx7 ON public.target_attempt_observations_p20270105 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx8; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstr_idx8 ON public.target_attempt_observations_p20270106 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstre_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX target_attempt_observations_p_started_at_provider_id_upstre_idx ON public.target_attempt_observations_p20261229 USING btree (started_at, provider_id, upstream_model, target_id, status);


--
-- Name: uq_allowance_reset_in_flight; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX uq_allowance_reset_in_flight ON public.provider_allowance_reset_requests USING btree (provider_id) WHERE (status = 'in_flight'::text);


--
-- Name: worker_telemetry_buckets_p202612_bucket_start_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX worker_telemetry_buckets_p202612_bucket_start_idx ON public.worker_telemetry_buckets_p202612 USING btree (bucket_start);


--
-- Name: worker_telemetry_buckets_p202701_bucket_start_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX worker_telemetry_buckets_p202701_bucket_start_idx ON public.worker_telemetry_buckets_p202701 USING btree (bucket_start);


--
-- Name: worker_telemetry_buckets_p202702_bucket_start_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX worker_telemetry_buckets_p202702_bucket_start_idx ON public.worker_telemetry_buckets_p202702 USING btree (bucket_start);


--
-- Name: audit_events_p202612_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_occurred_at_brin ATTACH PARTITION public.audit_events_p202612_occurred_at_idx;


--
-- Name: audit_events_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_p202612_pkey;


--
-- Name: audit_events_p202612_tenant_id_action_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_action_time ATTACH PARTITION public.audit_events_p202612_tenant_id_action_occurred_at_idx;


--
-- Name: audit_events_p202612_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_actor_time ATTACH PARTITION public.audit_events_p202612_tenant_id_actor_kind_actor_id_occurred_idx;


--
-- Name: audit_events_p202612_tenant_id_project_id_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_project_time ATTACH PARTITION public.audit_events_p202612_tenant_id_project_id_occurred_at_idx;


--
-- Name: audit_events_p202612_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_target_time ATTACH PARTITION public.audit_events_p202612_tenant_id_target_kind_target_id_occurr_idx;


--
-- Name: audit_events_p202701_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_occurred_at_brin ATTACH PARTITION public.audit_events_p202701_occurred_at_idx;


--
-- Name: audit_events_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_p202701_pkey;


--
-- Name: audit_events_p202701_tenant_id_action_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_action_time ATTACH PARTITION public.audit_events_p202701_tenant_id_action_occurred_at_idx;


--
-- Name: audit_events_p202701_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_actor_time ATTACH PARTITION public.audit_events_p202701_tenant_id_actor_kind_actor_id_occurred_idx;


--
-- Name: audit_events_p202701_tenant_id_project_id_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_project_time ATTACH PARTITION public.audit_events_p202701_tenant_id_project_id_occurred_at_idx;


--
-- Name: audit_events_p202701_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_target_time ATTACH PARTITION public.audit_events_p202701_tenant_id_target_kind_target_id_occurr_idx;


--
-- Name: audit_events_p202702_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_occurred_at_brin ATTACH PARTITION public.audit_events_p202702_occurred_at_idx;


--
-- Name: audit_events_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_p202702_pkey;


--
-- Name: audit_events_p202702_tenant_id_action_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_action_time ATTACH PARTITION public.audit_events_p202702_tenant_id_action_occurred_at_idx;


--
-- Name: audit_events_p202702_tenant_id_actor_kind_actor_id_occurred_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_actor_time ATTACH PARTITION public.audit_events_p202702_tenant_id_actor_kind_actor_id_occurred_idx;


--
-- Name: audit_events_p202702_tenant_id_project_id_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_project_time ATTACH PARTITION public.audit_events_p202702_tenant_id_project_id_occurred_at_idx;


--
-- Name: audit_events_p202702_tenant_id_target_kind_target_id_occurr_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_audit_events_tenant_target_time ATTACH PARTITION public.audit_events_p202702_tenant_id_target_kind_target_id_occurr_idx;


--
-- Name: billing_entries_p202612_api_key_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_api_key ATTACH PARTITION public.billing_entries_p202612_api_key_id_charged_at_idx;


--
-- Name: billing_entries_p202612_charged_at_attempt_id_key; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_charged_at_attempt_id_key ATTACH PARTITION public.billing_entries_p202612_charged_at_attempt_id_key;


--
-- Name: billing_entries_p202612_owner_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_owner_user ATTACH PARTITION public.billing_entries_p202612_owner_user_id_charged_at_idx;


--
-- Name: billing_entries_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_pkey ATTACH PARTITION public.billing_entries_p202612_pkey;


--
-- Name: billing_entries_p202612_project_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_project ATTACH PARTITION public.billing_entries_p202612_project_id_charged_at_idx;


--
-- Name: billing_entries_p202612_tenant_id_end_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_end_user ATTACH PARTITION public.billing_entries_p202612_tenant_id_end_user_id_charged_at_idx;


--
-- Name: billing_entries_p202701_api_key_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_api_key ATTACH PARTITION public.billing_entries_p202701_api_key_id_charged_at_idx;


--
-- Name: billing_entries_p202701_charged_at_attempt_id_key; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_charged_at_attempt_id_key ATTACH PARTITION public.billing_entries_p202701_charged_at_attempt_id_key;


--
-- Name: billing_entries_p202701_owner_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_owner_user ATTACH PARTITION public.billing_entries_p202701_owner_user_id_charged_at_idx;


--
-- Name: billing_entries_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_pkey ATTACH PARTITION public.billing_entries_p202701_pkey;


--
-- Name: billing_entries_p202701_project_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_project ATTACH PARTITION public.billing_entries_p202701_project_id_charged_at_idx;


--
-- Name: billing_entries_p202701_tenant_id_end_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_end_user ATTACH PARTITION public.billing_entries_p202701_tenant_id_end_user_id_charged_at_idx;


--
-- Name: billing_entries_p202702_api_key_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_api_key ATTACH PARTITION public.billing_entries_p202702_api_key_id_charged_at_idx;


--
-- Name: billing_entries_p202702_charged_at_attempt_id_key; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_charged_at_attempt_id_key ATTACH PARTITION public.billing_entries_p202702_charged_at_attempt_id_key;


--
-- Name: billing_entries_p202702_owner_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_owner_user ATTACH PARTITION public.billing_entries_p202702_owner_user_id_charged_at_idx;


--
-- Name: billing_entries_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.billing_entries_pkey ATTACH PARTITION public.billing_entries_p202702_pkey;


--
-- Name: billing_entries_p202702_project_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_project ATTACH PARTITION public.billing_entries_p202702_project_id_charged_at_idx;


--
-- Name: billing_entries_p202702_tenant_id_end_user_id_charged_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_billing_entries_end_user ATTACH PARTITION public.billing_entries_p202702_tenant_id_end_user_id_charged_at_idx;


--
-- Name: credential_mapping_reuses_p20261229_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20261229_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20261229_pkey;


--
-- Name: credential_mapping_reuses_p20261230_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20261230_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20261230_pkey;


--
-- Name: credential_mapping_reuses_p20261231_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20261231_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20261231_pkey;


--
-- Name: credential_mapping_reuses_p20270101_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270101_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270101_pkey;


--
-- Name: credential_mapping_reuses_p20270102_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270102_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270102_pkey;


--
-- Name: credential_mapping_reuses_p20270103_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270103_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270103_pkey;


--
-- Name: credential_mapping_reuses_p20270104_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270104_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270104_pkey;


--
-- Name: credential_mapping_reuses_p20270105_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270105_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270105_pkey;


--
-- Name: credential_mapping_reuses_p20270106_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_credential_mapping_reuses_interaction ATTACH PARTITION public.credential_mapping_reuses_p20270106_interaction_id_idx;


--
-- Name: credential_mapping_reuses_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.credential_mapping_reuses_pkey ATTACH PARTITION public.credential_mapping_reuses_p20270106_pkey;


--
-- Name: history_search_interactions_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20261229_pkey;


--
-- Name: history_search_interactions_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20261230_pkey;


--
-- Name: history_search_interactions_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20261231_pkey;


--
-- Name: history_search_interactions_p202612_principal_merged_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p202612_principal_merged_tokens_idx;


--
-- Name: history_search_interactions_p20261_principal_merged_tokens_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20261_principal_merged_tokens_idx1;


--
-- Name: history_search_interactions_p20261_principal_merged_tokens_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20261_principal_merged_tokens_idx2;


--
-- Name: history_search_interactions_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270101_pkey;


--
-- Name: history_search_interactions_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270102_pkey;


--
-- Name: history_search_interactions_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270103_pkey;


--
-- Name: history_search_interactions_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270104_pkey;


--
-- Name: history_search_interactions_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270105_pkey;


--
-- Name: history_search_interactions_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_interactions_pkey ATTACH PARTITION public.history_search_interactions_p20270106_pkey;


--
-- Name: history_search_interactions_p202701_principal_merged_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p202701_principal_merged_tokens_idx;


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20270_principal_merged_tokens_idx1;


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20270_principal_merged_tokens_idx2;


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20270_principal_merged_tokens_idx3;


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20270_principal_merged_tokens_idx4;


--
-- Name: history_search_interactions_p20270_principal_merged_tokens_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_tokens ATTACH PARTITION public.history_search_interactions_p20270_principal_merged_tokens_idx5;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx1;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx2;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx3;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx4;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx5;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx6; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx6;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx7; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx7;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_a_idx8; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_a_idx8;


--
-- Name: history_search_interactions_p_principal_root_id_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_interactions_scope ATTACH PARTITION public.history_search_interactions_p_principal_root_id_occurred_at_idx;


--
-- Name: history_search_segments_p20261229_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20261229_interaction_id_idx;


--
-- Name: history_search_segments_p20261229_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20261229_occurred_at_idx;


--
-- Name: history_search_segments_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20261229_pkey;


--
-- Name: history_search_segments_p20261229_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20261229_principal_tokens_idx;


--
-- Name: history_search_segments_p20261230_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20261230_interaction_id_idx;


--
-- Name: history_search_segments_p20261230_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20261230_occurred_at_idx;


--
-- Name: history_search_segments_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20261230_pkey;


--
-- Name: history_search_segments_p20261230_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20261230_principal_tokens_idx;


--
-- Name: history_search_segments_p20261231_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20261231_interaction_id_idx;


--
-- Name: history_search_segments_p20261231_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20261231_occurred_at_idx;


--
-- Name: history_search_segments_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20261231_pkey;


--
-- Name: history_search_segments_p20261231_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20261231_principal_tokens_idx;


--
-- Name: history_search_segments_p2026_partition_day_event_sequence__key; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2026_partition_day_event_sequence__key;


--
-- Name: history_search_segments_p2026_partition_day_event_sequence_key1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2026_partition_day_event_sequence_key1;


--
-- Name: history_search_segments_p2026_partition_day_event_sequence_key2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2026_partition_day_event_sequence_key2;


--
-- Name: history_search_segments_p2026_principal_root_id_interactio_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2026_principal_root_id_interactio_idx1;


--
-- Name: history_search_segments_p2026_principal_root_id_interactio_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2026_principal_root_id_interactio_idx2;


--
-- Name: history_search_segments_p2026_principal_root_id_interaction_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2026_principal_root_id_interaction_idx;


--
-- Name: history_search_segments_p20270101_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270101_interaction_id_idx;


--
-- Name: history_search_segments_p20270101_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270101_occurred_at_idx;


--
-- Name: history_search_segments_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270101_pkey;


--
-- Name: history_search_segments_p20270101_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270101_principal_tokens_idx;


--
-- Name: history_search_segments_p20270102_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270102_interaction_id_idx;


--
-- Name: history_search_segments_p20270102_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270102_occurred_at_idx;


--
-- Name: history_search_segments_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270102_pkey;


--
-- Name: history_search_segments_p20270102_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270102_principal_tokens_idx;


--
-- Name: history_search_segments_p20270103_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270103_interaction_id_idx;


--
-- Name: history_search_segments_p20270103_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270103_occurred_at_idx;


--
-- Name: history_search_segments_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270103_pkey;


--
-- Name: history_search_segments_p20270103_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270103_principal_tokens_idx;


--
-- Name: history_search_segments_p20270104_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270104_interaction_id_idx;


--
-- Name: history_search_segments_p20270104_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270104_occurred_at_idx;


--
-- Name: history_search_segments_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270104_pkey;


--
-- Name: history_search_segments_p20270104_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270104_principal_tokens_idx;


--
-- Name: history_search_segments_p20270105_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270105_interaction_id_idx;


--
-- Name: history_search_segments_p20270105_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270105_occurred_at_idx;


--
-- Name: history_search_segments_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270105_pkey;


--
-- Name: history_search_segments_p20270105_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270105_principal_tokens_idx;


--
-- Name: history_search_segments_p20270106_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_interaction ATTACH PARTITION public.history_search_segments_p20270106_interaction_id_idx;


--
-- Name: history_search_segments_p20270106_occurred_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_recent ATTACH PARTITION public.history_search_segments_p20270106_occurred_at_idx;


--
-- Name: history_search_segments_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_pkey ATTACH PARTITION public.history_search_segments_p20270106_pkey;


--
-- Name: history_search_segments_p20270106_principal_tokens_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_tokens ATTACH PARTITION public.history_search_segments_p20270106_principal_tokens_idx;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence__key; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence__key;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence_key1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence_key1;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence_key2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence_key2;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence_key3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence_key3;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence_key4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence_key4;


--
-- Name: history_search_segments_p2027_partition_day_event_sequence_key5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.history_search_segments_partition_day_event_sequence_segmen_key ATTACH PARTITION public.history_search_segments_p2027_partition_day_event_sequence_key5;


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interactio_idx1;


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interactio_idx2;


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interactio_idx3;


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interactio_idx4;


--
-- Name: history_search_segments_p2027_principal_root_id_interactio_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interactio_idx5;


--
-- Name: history_search_segments_p2027_principal_root_id_interaction_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_history_search_segments_scope ATTACH PARTITION public.history_search_segments_p2027_principal_root_id_interaction_idx;


--
-- Name: inference_run_observations_p20261229_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20261229_generation_node_id_idx;


--
-- Name: inference_run_observations_p20261229_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20261229_id_idx;


--
-- Name: inference_run_observations_p20261229_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20261229_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20261229_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20261229_last_active_at_idx;


--
-- Name: inference_run_observations_p20261229_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20261229_parent_run_id_idx;


--
-- Name: inference_run_observations_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20261229_pkey;


--
-- Name: inference_run_observations_p20261229_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20261229_started_at_id_idx;


--
-- Name: inference_run_observations_p20261230_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20261230_generation_node_id_idx;


--
-- Name: inference_run_observations_p20261230_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20261230_id_idx;


--
-- Name: inference_run_observations_p20261230_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20261230_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20261230_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20261230_last_active_at_idx;


--
-- Name: inference_run_observations_p20261230_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20261230_parent_run_id_idx;


--
-- Name: inference_run_observations_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20261230_pkey;


--
-- Name: inference_run_observations_p20261230_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20261230_started_at_id_idx;


--
-- Name: inference_run_observations_p20261231_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20261231_generation_node_id_idx;


--
-- Name: inference_run_observations_p20261231_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20261231_id_idx;


--
-- Name: inference_run_observations_p20261231_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20261231_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20261231_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20261231_last_active_at_idx;


--
-- Name: inference_run_observations_p20261231_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20261231_parent_run_id_idx;


--
-- Name: inference_run_observations_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20261231_pkey;


--
-- Name: inference_run_observations_p20261231_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20261231_started_at_id_idx;


--
-- Name: inference_run_observations_p20270101_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270101_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270101_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270101_id_idx;


--
-- Name: inference_run_observations_p20270101_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270101_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270101_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270101_last_active_at_idx;


--
-- Name: inference_run_observations_p20270101_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270101_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270101_pkey;


--
-- Name: inference_run_observations_p20270101_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270101_started_at_id_idx;


--
-- Name: inference_run_observations_p20270102_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270102_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270102_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270102_id_idx;


--
-- Name: inference_run_observations_p20270102_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270102_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270102_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270102_last_active_at_idx;


--
-- Name: inference_run_observations_p20270102_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270102_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270102_pkey;


--
-- Name: inference_run_observations_p20270102_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270102_started_at_id_idx;


--
-- Name: inference_run_observations_p20270103_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270103_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270103_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270103_id_idx;


--
-- Name: inference_run_observations_p20270103_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270103_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270103_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270103_last_active_at_idx;


--
-- Name: inference_run_observations_p20270103_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270103_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270103_pkey;


--
-- Name: inference_run_observations_p20270103_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270103_started_at_id_idx;


--
-- Name: inference_run_observations_p20270104_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270104_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270104_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270104_id_idx;


--
-- Name: inference_run_observations_p20270104_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270104_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270104_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270104_last_active_at_idx;


--
-- Name: inference_run_observations_p20270104_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270104_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270104_pkey;


--
-- Name: inference_run_observations_p20270104_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270104_started_at_id_idx;


--
-- Name: inference_run_observations_p20270105_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270105_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270105_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270105_id_idx;


--
-- Name: inference_run_observations_p20270105_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270105_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270105_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270105_last_active_at_idx;


--
-- Name: inference_run_observations_p20270105_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270105_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270105_pkey;


--
-- Name: inference_run_observations_p20270105_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270105_started_at_id_idx;


--
-- Name: inference_run_observations_p20270106_generation_node_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_generation ATTACH PARTITION public.inference_run_observations_p20270106_generation_node_id_idx;


--
-- Name: inference_run_observations_p20270106_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_id ATTACH PARTITION public.inference_run_observations_p20270106_id_idx;


--
-- Name: inference_run_observations_p20270106_interaction_id_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_tools ATTACH PARTITION public.inference_run_observations_p20270106_interaction_id_id_idx;


--
-- Name: inference_run_observations_p20270106_last_active_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_waiting_active ATTACH PARTITION public.inference_run_observations_p20270106_last_active_at_idx;


--
-- Name: inference_run_observations_p20270106_parent_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_parent ATTACH PARTITION public.inference_run_observations_p20270106_parent_run_id_idx;


--
-- Name: inference_run_observations_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.inference_run_observations_pkey ATTACH PARTITION public.inference_run_observations_p20270106_pkey;


--
-- Name: inference_run_observations_p20270106_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_failed_window ATTACH PARTITION public.inference_run_observations_p20270106_started_at_id_idx;


--
-- Name: inference_run_observations_p20_interaction_id_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p20_interaction_id_started_at_id_idx;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx1;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx2;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx3;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx4;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx5;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx6; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx6;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx7; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx7;


--
-- Name: inference_run_observations_p2_interaction_id_started_at_id_idx8; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_inference_runs_interaction ATTACH PARTITION public.inference_run_observations_p2_interaction_id_started_at_id_idx8;


--
-- Name: interaction_observations_p20261229_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20261229_id_idx;


--
-- Name: interaction_observations_p20261229_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20261229_last_active_at_id_idx;


--
-- Name: interaction_observations_p20261229_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20261229_owner_replica_id_idx;


--
-- Name: interaction_observations_p20261229_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20261229_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20261229_pkey;


--
-- Name: interaction_observations_p20261229_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20261229_project_id_idx;


--
-- Name: interaction_observations_p2026122_root_id_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p2026122_root_id_last_active_at_id_idx;


--
-- Name: interaction_observations_p20261230_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20261230_id_idx;


--
-- Name: interaction_observations_p20261230_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20261230_last_active_at_id_idx;


--
-- Name: interaction_observations_p20261230_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20261230_owner_replica_id_idx;


--
-- Name: interaction_observations_p20261230_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20261230_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20261230_pkey;


--
-- Name: interaction_observations_p20261230_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20261230_project_id_idx;


--
-- Name: interaction_observations_p20261231_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20261231_id_idx;


--
-- Name: interaction_observations_p20261231_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20261231_last_active_at_id_idx;


--
-- Name: interaction_observations_p20261231_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20261231_owner_replica_id_idx;


--
-- Name: interaction_observations_p20261231_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20261231_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20261231_pkey;


--
-- Name: interaction_observations_p20261231_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20261231_project_id_idx;


--
-- Name: interaction_observations_p2026123_root_id_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p2026123_root_id_last_active_at_id_idx;


--
-- Name: interaction_observations_p202612_root_id_last_active_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202612_root_id_last_active_at_id_idx1;


--
-- Name: interaction_observations_p20261_principal_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p20261_principal_last_active_at_id_idx;


--
-- Name: interaction_observations_p2026_principal_last_active_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2026_principal_last_active_at_id_idx1;


--
-- Name: interaction_observations_p2026_principal_last_active_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2026_principal_last_active_at_id_idx2;


--
-- Name: interaction_observations_p20270101_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270101_id_idx;


--
-- Name: interaction_observations_p20270101_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270101_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270101_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270101_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270101_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270101_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270101_pkey;


--
-- Name: interaction_observations_p20270101_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270101_project_id_idx;


--
-- Name: interaction_observations_p20270102_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270102_id_idx;


--
-- Name: interaction_observations_p20270102_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270102_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270102_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270102_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270102_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270102_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270102_pkey;


--
-- Name: interaction_observations_p20270102_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270102_project_id_idx;


--
-- Name: interaction_observations_p20270103_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270103_id_idx;


--
-- Name: interaction_observations_p20270103_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270103_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270103_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270103_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270103_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270103_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270103_pkey;


--
-- Name: interaction_observations_p20270103_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270103_project_id_idx;


--
-- Name: interaction_observations_p20270104_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270104_id_idx;


--
-- Name: interaction_observations_p20270104_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270104_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270104_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270104_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270104_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270104_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270104_pkey;


--
-- Name: interaction_observations_p20270104_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270104_project_id_idx;


--
-- Name: interaction_observations_p20270105_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270105_id_idx;


--
-- Name: interaction_observations_p20270105_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270105_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270105_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270105_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270105_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270105_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270105_pkey;


--
-- Name: interaction_observations_p20270105_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270105_project_id_idx;


--
-- Name: interaction_observations_p20270106_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_id ATTACH PARTITION public.interaction_observations_p20270106_id_idx;


--
-- Name: interaction_observations_p20270106_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_activity ATTACH PARTITION public.interaction_observations_p20270106_last_active_at_id_idx;


--
-- Name: interaction_observations_p20270106_owner_replica_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_owner_active ATTACH PARTITION public.interaction_observations_p20270106_owner_replica_id_idx;


--
-- Name: interaction_observations_p20270106_parent_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_parent ATTACH PARTITION public.interaction_observations_p20270106_parent_interaction_id_idx;


--
-- Name: interaction_observations_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.interaction_observations_pkey ATTACH PARTITION public.interaction_observations_p20270106_pkey;


--
-- Name: interaction_observations_p20270106_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_project ATTACH PARTITION public.interaction_observations_p20270106_project_id_idx;


--
-- Name: interaction_observations_p2027010_root_id_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p2027010_root_id_last_active_at_id_idx;


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202701_root_id_last_active_at_id_idx1;


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202701_root_id_last_active_at_id_idx2;


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202701_root_id_last_active_at_id_idx3;


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202701_root_id_last_active_at_id_idx4;


--
-- Name: interaction_observations_p202701_root_id_last_active_at_id_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_window ATTACH PARTITION public.interaction_observations_p202701_root_id_last_active_at_id_idx5;


--
-- Name: interaction_observations_p20270_principal_last_active_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p20270_principal_last_active_at_id_idx;


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2027_principal_last_active_at_id_idx1;


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2027_principal_last_active_at_id_idx2;


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2027_principal_last_active_at_id_idx3;


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2027_principal_last_active_at_id_idx4;


--
-- Name: interaction_observations_p2027_principal_last_active_at_id_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_principal_activity ATTACH PARTITION public.interaction_observations_p2027_principal_last_active_at_id_idx5;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx1;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx2;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx3;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx4;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx5;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx6; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx6;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx7; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx7;


--
-- Name: interaction_observations_p202_status_api_key_name_last_act_idx8; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_act_idx8;


--
-- Name: interaction_observations_p202_status_api_key_name_last_acti_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_interaction_observations_filter ATTACH PARTITION public.interaction_observations_p202_status_api_key_name_last_acti_idx;


--
-- Name: model_turn_observations_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20261229_pkey;


--
-- Name: model_turn_observations_p20261229_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20261229_project_id_idx;


--
-- Name: model_turn_observations_p20261229_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20261229_run_id_status_idx;


--
-- Name: model_turn_observations_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20261230_pkey;


--
-- Name: model_turn_observations_p20261230_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20261230_project_id_idx;


--
-- Name: model_turn_observations_p20261230_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20261230_run_id_status_idx;


--
-- Name: model_turn_observations_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20261231_pkey;


--
-- Name: model_turn_observations_p20261231_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20261231_project_id_idx;


--
-- Name: model_turn_observations_p20261231_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20261231_run_id_status_idx;


--
-- Name: model_turn_observations_p20261_interaction_id_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p20261_interaction_id_started_at_id_idx;


--
-- Name: model_turn_observations_p2026_interaction_id_started_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2026_interaction_id_started_at_id_idx1;


--
-- Name: model_turn_observations_p2026_interaction_id_started_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2026_interaction_id_started_at_id_idx2;


--
-- Name: model_turn_observations_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270101_pkey;


--
-- Name: model_turn_observations_p20270101_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270101_project_id_idx;


--
-- Name: model_turn_observations_p20270101_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270101_run_id_status_idx;


--
-- Name: model_turn_observations_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270102_pkey;


--
-- Name: model_turn_observations_p20270102_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270102_project_id_idx;


--
-- Name: model_turn_observations_p20270102_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270102_run_id_status_idx;


--
-- Name: model_turn_observations_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270103_pkey;


--
-- Name: model_turn_observations_p20270103_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270103_project_id_idx;


--
-- Name: model_turn_observations_p20270103_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270103_run_id_status_idx;


--
-- Name: model_turn_observations_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270104_pkey;


--
-- Name: model_turn_observations_p20270104_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270104_project_id_idx;


--
-- Name: model_turn_observations_p20270104_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270104_run_id_status_idx;


--
-- Name: model_turn_observations_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270105_pkey;


--
-- Name: model_turn_observations_p20270105_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270105_project_id_idx;


--
-- Name: model_turn_observations_p20270105_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270105_run_id_status_idx;


--
-- Name: model_turn_observations_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.model_turn_observations_pkey ATTACH PARTITION public.model_turn_observations_p20270106_pkey;


--
-- Name: model_turn_observations_p20270106_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_project ATTACH PARTITION public.model_turn_observations_p20270106_project_id_idx;


--
-- Name: model_turn_observations_p20270106_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_run_status ATTACH PARTITION public.model_turn_observations_p20270106_run_id_status_idx;


--
-- Name: model_turn_observations_p20270_interaction_id_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p20270_interaction_id_started_at_id_idx;


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2027_interaction_id_started_at_id_idx1;


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2027_interaction_id_started_at_id_idx2;


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2027_interaction_id_started_at_id_idx3;


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2027_interaction_id_started_at_id_idx4;


--
-- Name: model_turn_observations_p2027_interaction_id_started_at_id_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_model_turns_interaction ATTACH PARTITION public.model_turn_observations_p2027_interaction_id_started_at_id_idx5;


--
-- Name: observation_ephemeral_refs_p20261229_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20261229_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20261229_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20261229_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20261229_pkey;


--
-- Name: observation_ephemeral_refs_p20261229_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20261229_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20261230_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20261230_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20261230_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20261230_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20261230_pkey;


--
-- Name: observation_ephemeral_refs_p20261230_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20261230_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20261231_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20261231_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20261231_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20261231_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20261231_pkey;


--
-- Name: observation_ephemeral_refs_p20261231_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20261231_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270101_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270101_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270101_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270101_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270101_pkey;


--
-- Name: observation_ephemeral_refs_p20270101_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270101_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270102_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270102_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270102_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270102_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270102_pkey;


--
-- Name: observation_ephemeral_refs_p20270102_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270102_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270103_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270103_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270103_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270103_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270103_pkey;


--
-- Name: observation_ephemeral_refs_p20270103_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270103_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270104_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270104_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270104_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270104_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270104_pkey;


--
-- Name: observation_ephemeral_refs_p20270104_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270104_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270105_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270105_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270105_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270105_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270105_pkey;


--
-- Name: observation_ephemeral_refs_p20270105_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270105_run_id_idx;


--
-- Name: observation_ephemeral_refs_p20270106_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_expiry ATTACH PARTITION public.observation_ephemeral_refs_p20270106_expires_at_idx;


--
-- Name: observation_ephemeral_refs_p20270106_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_interaction ATTACH PARTITION public.observation_ephemeral_refs_p20270106_interaction_id_idx;


--
-- Name: observation_ephemeral_refs_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_ephemeral_refs_pkey ATTACH PARTITION public.observation_ephemeral_refs_p20270106_pkey;


--
-- Name: observation_ephemeral_refs_p20270106_run_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_ephemeral_refs_run ATTACH PARTITION public.observation_ephemeral_refs_p20270106_run_id_idx;


--
-- Name: observation_event_contents_p20261229_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20261229_content_id_idx;


--
-- Name: observation_event_contents_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20261229_pkey;


--
-- Name: observation_event_contents_p20261229_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20261229_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20261230_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20261230_content_id_idx;


--
-- Name: observation_event_contents_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20261230_pkey;


--
-- Name: observation_event_contents_p20261230_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20261230_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20261231_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20261231_content_id_idx;


--
-- Name: observation_event_contents_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20261231_pkey;


--
-- Name: observation_event_contents_p20261231_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20261231_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270101_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270101_content_id_idx;


--
-- Name: observation_event_contents_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270101_pkey;


--
-- Name: observation_event_contents_p20270101_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270101_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270102_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270102_content_id_idx;


--
-- Name: observation_event_contents_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270102_pkey;


--
-- Name: observation_event_contents_p20270102_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270102_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270103_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270103_content_id_idx;


--
-- Name: observation_event_contents_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270103_pkey;


--
-- Name: observation_event_contents_p20270103_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270103_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270104_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270104_content_id_idx;


--
-- Name: observation_event_contents_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270104_pkey;


--
-- Name: observation_event_contents_p20270104_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270104_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270105_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270105_content_id_idx;


--
-- Name: observation_event_contents_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270105_pkey;


--
-- Name: observation_event_contents_p20270105_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270105_tool_id_sequence_idx;


--
-- Name: observation_event_contents_p20270106_content_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_content ATTACH PARTITION public.observation_event_contents_p20270106_content_id_idx;


--
-- Name: observation_event_contents_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_event_contents_pkey ATTACH PARTITION public.observation_event_contents_p20270106_pkey;


--
-- Name: observation_event_contents_p20270106_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_event_contents_tool ATTACH PARTITION public.observation_event_contents_p20270106_tool_id_sequence_idx;


--
-- Name: observation_events_p20261229_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20261229_commit_xid_sequence_idx;


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20261229_interaction_id_sequence_idx;


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20261229_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20261229_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20261229_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20261229_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20261229_operation_id_sequence_idx;


--
-- Name: observation_events_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20261229_pkey;


--
-- Name: observation_events_p20261229_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20261229_rejection_id_sequence_idx;


--
-- Name: observation_events_p20261229_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20261229_run_id_sequence_idx;


--
-- Name: observation_events_p20261229_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20261229_sequence_idx;


--
-- Name: observation_events_p20261229_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20261229_tool_id_sequence_idx;


--
-- Name: observation_events_p20261230_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20261230_commit_xid_sequence_idx;


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20261230_interaction_id_sequence_idx;


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20261230_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20261230_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20261230_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20261230_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20261230_operation_id_sequence_idx;


--
-- Name: observation_events_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20261230_pkey;


--
-- Name: observation_events_p20261230_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20261230_rejection_id_sequence_idx;


--
-- Name: observation_events_p20261230_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20261230_run_id_sequence_idx;


--
-- Name: observation_events_p20261230_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20261230_sequence_idx;


--
-- Name: observation_events_p20261230_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20261230_tool_id_sequence_idx;


--
-- Name: observation_events_p20261231_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20261231_commit_xid_sequence_idx;


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20261231_interaction_id_sequence_idx;


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20261231_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20261231_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20261231_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20261231_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20261231_operation_id_sequence_idx;


--
-- Name: observation_events_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20261231_pkey;


--
-- Name: observation_events_p20261231_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20261231_rejection_id_sequence_idx;


--
-- Name: observation_events_p20261231_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20261231_run_id_sequence_idx;


--
-- Name: observation_events_p20261231_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20261231_sequence_idx;


--
-- Name: observation_events_p20261231_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20261231_tool_id_sequence_idx;


--
-- Name: observation_events_p20270101_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270101_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270101_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270101_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270101_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270101_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270101_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270101_operation_id_sequence_idx;


--
-- Name: observation_events_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270101_pkey;


--
-- Name: observation_events_p20270101_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270101_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270101_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270101_run_id_sequence_idx;


--
-- Name: observation_events_p20270101_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270101_sequence_idx;


--
-- Name: observation_events_p20270101_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270101_tool_id_sequence_idx;


--
-- Name: observation_events_p20270102_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270102_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270102_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270102_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270102_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270102_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270102_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270102_operation_id_sequence_idx;


--
-- Name: observation_events_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270102_pkey;


--
-- Name: observation_events_p20270102_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270102_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270102_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270102_run_id_sequence_idx;


--
-- Name: observation_events_p20270102_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270102_sequence_idx;


--
-- Name: observation_events_p20270102_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270102_tool_id_sequence_idx;


--
-- Name: observation_events_p20270103_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270103_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270103_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270103_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270103_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270103_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270103_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270103_operation_id_sequence_idx;


--
-- Name: observation_events_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270103_pkey;


--
-- Name: observation_events_p20270103_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270103_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270103_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270103_run_id_sequence_idx;


--
-- Name: observation_events_p20270103_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270103_sequence_idx;


--
-- Name: observation_events_p20270103_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270103_tool_id_sequence_idx;


--
-- Name: observation_events_p20270104_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270104_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270104_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270104_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270104_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270104_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270104_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270104_operation_id_sequence_idx;


--
-- Name: observation_events_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270104_pkey;


--
-- Name: observation_events_p20270104_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270104_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270104_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270104_run_id_sequence_idx;


--
-- Name: observation_events_p20270104_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270104_sequence_idx;


--
-- Name: observation_events_p20270104_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270104_tool_id_sequence_idx;


--
-- Name: observation_events_p20270105_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270105_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270105_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270105_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270105_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270105_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270105_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270105_operation_id_sequence_idx;


--
-- Name: observation_events_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270105_pkey;


--
-- Name: observation_events_p20270105_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270105_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270105_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270105_run_id_sequence_idx;


--
-- Name: observation_events_p20270105_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270105_sequence_idx;


--
-- Name: observation_events_p20270105_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270105_tool_id_sequence_idx;


--
-- Name: observation_events_p20270106_commit_xid_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_commit_xid ATTACH PARTITION public.observation_events_p20270106_commit_xid_sequence_idx;


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_interaction ATTACH PARTITION public.observation_events_p20270106_interaction_id_sequence_idx;


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_context_kinds ATTACH PARTITION public.observation_events_p20270106_interaction_id_sequence_idx1;


--
-- Name: observation_events_p20270106_interaction_id_sequence_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_visible ATTACH PARTITION public.observation_events_p20270106_interaction_id_sequence_idx2;


--
-- Name: observation_events_p20270106_operation_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_operation ATTACH PARTITION public.observation_events_p20270106_operation_id_sequence_idx;


--
-- Name: observation_events_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_events_pkey ATTACH PARTITION public.observation_events_p20270106_pkey;


--
-- Name: observation_events_p20270106_rejection_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_rejection ATTACH PARTITION public.observation_events_p20270106_rejection_id_sequence_idx;


--
-- Name: observation_events_p20270106_run_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_run ATTACH PARTITION public.observation_events_p20270106_run_id_sequence_idx;


--
-- Name: observation_events_p20270106_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_credential_hit ATTACH PARTITION public.observation_events_p20270106_sequence_idx;


--
-- Name: observation_events_p20270106_tool_id_sequence_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_events_tool ATTACH PARTITION public.observation_events_p20270106_tool_id_sequence_idx;


--
-- Name: observation_tail_sources_p20261229_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20261229_expires_at_idx;


--
-- Name: observation_tail_sources_p20261229_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20261229_interaction_id_idx;


--
-- Name: observation_tail_sources_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20261229_pkey;


--
-- Name: observation_tail_sources_p20261229_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20261229_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20261230_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20261230_expires_at_idx;


--
-- Name: observation_tail_sources_p20261230_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20261230_interaction_id_idx;


--
-- Name: observation_tail_sources_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20261230_pkey;


--
-- Name: observation_tail_sources_p20261230_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20261230_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20261231_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20261231_expires_at_idx;


--
-- Name: observation_tail_sources_p20261231_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20261231_interaction_id_idx;


--
-- Name: observation_tail_sources_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20261231_pkey;


--
-- Name: observation_tail_sources_p20261231_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20261231_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270101_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270101_expires_at_idx;


--
-- Name: observation_tail_sources_p20270101_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270101_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270101_pkey;


--
-- Name: observation_tail_sources_p20270101_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270101_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270102_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270102_expires_at_idx;


--
-- Name: observation_tail_sources_p20270102_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270102_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270102_pkey;


--
-- Name: observation_tail_sources_p20270102_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270102_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270103_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270103_expires_at_idx;


--
-- Name: observation_tail_sources_p20270103_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270103_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270103_pkey;


--
-- Name: observation_tail_sources_p20270103_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270103_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270104_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270104_expires_at_idx;


--
-- Name: observation_tail_sources_p20270104_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270104_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270104_pkey;


--
-- Name: observation_tail_sources_p20270104_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270104_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270105_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270105_expires_at_idx;


--
-- Name: observation_tail_sources_p20270105_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270105_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270105_pkey;


--
-- Name: observation_tail_sources_p20270105_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270105_principal_last_unit_hash_idx;


--
-- Name: observation_tail_sources_p20270106_expires_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_expiry ATTACH PARTITION public.observation_tail_sources_p20270106_expires_at_idx;


--
-- Name: observation_tail_sources_p20270106_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_interaction ATTACH PARTITION public.observation_tail_sources_p20270106_interaction_id_idx;


--
-- Name: observation_tail_sources_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.observation_tail_sources_pkey ATTACH PARTITION public.observation_tail_sources_p20270106_pkey;


--
-- Name: observation_tail_sources_p20270106_principal_last_unit_hash_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_observation_tail_sources_hash ATTACH PARTITION public.observation_tail_sources_p20270106_principal_last_unit_hash_idx;


--
-- Name: provider_allowance_samples_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_pkey ATTACH PARTITION public.provider_allowance_samples_p202612_pkey;


--
-- Name: provider_allowance_samples_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_pkey ATTACH PARTITION public.provider_allowance_samples_p202701_pkey;


--
-- Name: provider_allowance_samples_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_pkey ATTACH PARTITION public.provider_allowance_samples_p202702_pkey;


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sa_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_provider_allowance_samples_item_time ATTACH PARTITION public.provider_allowance_samples_p2_provider_id_allowance_key_sa_idx1;


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sa_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_provider_allowance_samples_item_time ATTACH PARTITION public.provider_allowance_samples_p2_provider_id_allowance_key_sa_idx2;


--
-- Name: provider_allowance_samples_p2_provider_id_allowance_key_sam_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_provider_allowance_samples_item_time ATTACH PARTITION public.provider_allowance_samples_p2_provider_id_allowance_key_sam_idx;


--
-- Name: provider_allowance_samples_v2_p202611_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_v2_pkey ATTACH PARTITION public.provider_allowance_samples_v2_p202611_pkey;


--
-- Name: provider_allowance_samples_v2_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_v2_pkey ATTACH PARTITION public.provider_allowance_samples_v2_p202612_pkey;


--
-- Name: provider_allowance_samples_v2_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_v2_pkey ATTACH PARTITION public.provider_allowance_samples_v2_p202701_pkey;


--
-- Name: provider_allowance_samples_v2_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.provider_allowance_samples_v2_pkey ATTACH PARTITION public.provider_allowance_samples_v2_p202702_pkey;


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity__idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_allowance_sample_history ATTACH PARTITION public.provider_allowance_samples_v2_provider_id_account_identity__idx;


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_allowance_sample_history ATTACH PARTITION public.provider_allowance_samples_v2_provider_id_account_identity_idx1;


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_allowance_sample_history ATTACH PARTITION public.provider_allowance_samples_v2_provider_id_account_identity_idx2;


--
-- Name: provider_allowance_samples_v2_provider_id_account_identity_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_allowance_sample_history ATTACH PARTITION public.provider_allowance_samples_v2_provider_id_account_identity_idx3;


--
-- Name: rejected_request_observations_p20261229_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20261229_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20261229_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20261229_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20261229_pkey;


--
-- Name: rejected_request_observations_p20261229_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20261229_project_id_idx;


--
-- Name: rejected_request_observations_p20261230_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20261230_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20261230_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20261230_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20261230_pkey;


--
-- Name: rejected_request_observations_p20261230_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20261230_project_id_idx;


--
-- Name: rejected_request_observations_p20261231_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20261231_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20261231_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20261231_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20261231_pkey;


--
-- Name: rejected_request_observations_p20261231_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20261231_project_id_idx;


--
-- Name: rejected_request_observations_p20270101_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270101_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270101_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270101_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270101_pkey;


--
-- Name: rejected_request_observations_p20270101_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270101_project_id_idx;


--
-- Name: rejected_request_observations_p20270102_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270102_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270102_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270102_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270102_pkey;


--
-- Name: rejected_request_observations_p20270102_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270102_project_id_idx;


--
-- Name: rejected_request_observations_p20270103_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270103_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270103_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270103_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270103_pkey;


--
-- Name: rejected_request_observations_p20270103_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270103_project_id_idx;


--
-- Name: rejected_request_observations_p20270104_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270104_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270104_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270104_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270104_pkey;


--
-- Name: rejected_request_observations_p20270104_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270104_project_id_idx;


--
-- Name: rejected_request_observations_p20270105_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270105_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270105_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270105_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270105_pkey;


--
-- Name: rejected_request_observations_p20270105_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270105_project_id_idx;


--
-- Name: rejected_request_observations_p20270106_coalesce_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_client_error_window ATTACH PARTITION public.rejected_request_observations_p20270106_coalesce_id_idx;


--
-- Name: rejected_request_observations_p20270106_occurred_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_window ATTACH PARTITION public.rejected_request_observations_p20270106_occurred_at_id_idx;


--
-- Name: rejected_request_observations_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.rejected_request_observations_pkey ATTACH PARTITION public.rejected_request_observations_p20270106_pkey;


--
-- Name: rejected_request_observations_p20270106_project_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_rejected_requests_project ATTACH PARTITION public.rejected_request_observations_p20270106_project_id_idx;


--
-- Name: target_attempt_observations_p20261229_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20261229_interaction_id_idx;


--
-- Name: target_attempt_observations_p20261229_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20261229_pkey;


--
-- Name: target_attempt_observations_p20261229_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20261229_run_id_status_idx;


--
-- Name: target_attempt_observations_p20261229_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20261229_started_at_id_idx;


--
-- Name: target_attempt_observations_p20261229_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20261229_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20261230_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20261230_interaction_id_idx;


--
-- Name: target_attempt_observations_p20261230_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20261230_pkey;


--
-- Name: target_attempt_observations_p20261230_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20261230_run_id_status_idx;


--
-- Name: target_attempt_observations_p20261230_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20261230_started_at_id_idx;


--
-- Name: target_attempt_observations_p20261230_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20261230_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20261231_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20261231_interaction_id_idx;


--
-- Name: target_attempt_observations_p20261231_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20261231_pkey;


--
-- Name: target_attempt_observations_p20261231_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20261231_run_id_status_idx;


--
-- Name: target_attempt_observations_p20261231_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20261231_started_at_id_idx;


--
-- Name: target_attempt_observations_p20261231_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20261231_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270101_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270101_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270101_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270101_pkey;


--
-- Name: target_attempt_observations_p20270101_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270101_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270101_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270101_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270101_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270101_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270102_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270102_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270102_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270102_pkey;


--
-- Name: target_attempt_observations_p20270102_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270102_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270102_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270102_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270102_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270102_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270103_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270103_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270103_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270103_pkey;


--
-- Name: target_attempt_observations_p20270103_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270103_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270103_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270103_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270103_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270103_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270104_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270104_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270104_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270104_pkey;


--
-- Name: target_attempt_observations_p20270104_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270104_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270104_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270104_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270104_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270104_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270105_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270105_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270105_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270105_pkey;


--
-- Name: target_attempt_observations_p20270105_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270105_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270105_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270105_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270105_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270105_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20270106_interaction_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_interaction ATTACH PARTITION public.target_attempt_observations_p20270106_interaction_id_idx;


--
-- Name: target_attempt_observations_p20270106_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.target_attempt_observations_pkey ATTACH PARTITION public.target_attempt_observations_p20270106_pkey;


--
-- Name: target_attempt_observations_p20270106_run_id_status_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_run_status ATTACH PARTITION public.target_attempt_observations_p20270106_run_id_status_idx;


--
-- Name: target_attempt_observations_p20270106_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_upstream_error_window ATTACH PARTITION public.target_attempt_observations_p20270106_started_at_id_idx;


--
-- Name: target_attempt_observations_p20270106_worker_id_started_at_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_worker_started ATTACH PARTITION public.target_attempt_observations_p20270106_worker_id_started_at_idx;


--
-- Name: target_attempt_observations_p20_model_turn_id_started_at_id_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p20_model_turn_id_started_at_id_idx;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx1;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx2;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx3;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx4;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx5;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx6; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx6;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx7; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx7;


--
-- Name: target_attempt_observations_p2_model_turn_id_started_at_id_idx8; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_turn ATTACH PARTITION public.target_attempt_observations_p2_model_turn_id_started_at_id_idx8;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx1; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx1;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx2; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx2;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx3; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx3;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx4; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx4;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx5; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx5;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx6; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx6;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx7; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx7;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstr_idx8; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstr_idx8;


--
-- Name: target_attempt_observations_p_started_at_provider_id_upstre_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_target_attempts_analytics ATTACH PARTITION public.target_attempt_observations_p_started_at_provider_id_upstre_idx;


--
-- Name: worker_telemetry_buckets_p202612_bucket_start_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_worker_telemetry_buckets_bucket_start ATTACH PARTITION public.worker_telemetry_buckets_p202612_bucket_start_idx;


--
-- Name: worker_telemetry_buckets_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_buckets_pkey ATTACH PARTITION public.worker_telemetry_buckets_p202612_pkey;


--
-- Name: worker_telemetry_buckets_p202701_bucket_start_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_worker_telemetry_buckets_bucket_start ATTACH PARTITION public.worker_telemetry_buckets_p202701_bucket_start_idx;


--
-- Name: worker_telemetry_buckets_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_buckets_pkey ATTACH PARTITION public.worker_telemetry_buckets_p202701_pkey;


--
-- Name: worker_telemetry_buckets_p202702_bucket_start_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.idx_worker_telemetry_buckets_bucket_start ATTACH PARTITION public.worker_telemetry_buckets_p202702_bucket_start_idx;


--
-- Name: worker_telemetry_buckets_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_buckets_pkey ATTACH PARTITION public.worker_telemetry_buckets_p202702_pkey;


--
-- Name: worker_telemetry_gpu_buckets_p202612_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_gpu_buckets_pkey ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202612_pkey;


--
-- Name: worker_telemetry_gpu_buckets_p202701_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_gpu_buckets_pkey ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202701_pkey;


--
-- Name: worker_telemetry_gpu_buckets_p202702_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.worker_telemetry_gpu_buckets_pkey ATTACH PARTITION public.worker_telemetry_gpu_buckets_p202702_pkey;


--
-- Name: stats_api_keys_project_enabled; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_api_keys_project_enabled (ndistinct, dependencies) ON project_id, is_enabled FROM public.api_keys;


--
-- Name: stats_audit_events_tenant_project_action; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_audit_events_tenant_project_action (ndistinct, dependencies) ON tenant_id, project_id, domain, action FROM public.audit_events;


--
-- Name: stats_billing_entries_tenant_project_key; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_billing_entries_tenant_project_key (ndistinct, dependencies) ON tenant_id, api_key_id, project_id FROM public.billing_entries;


--
-- Name: stats_interaction_obs_project_status; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_interaction_obs_project_status (ndistinct, dependencies) ON project_id, status FROM public.interaction_observations;


--
-- Name: stats_model_backends_model_provider; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_model_backends_model_provider (ndistinct, dependencies) ON model_id, backend_kind, provider_id, enabled FROM public.model_backends;


--
-- Name: stats_provider_models_provider_presence; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_provider_models_provider_presence (ndistinct, dependencies) ON provider_id, presence, selection_policy FROM public.provider_models;


--
-- Name: stats_target_attempts_provider_model; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_target_attempts_provider_model (ndistinct, dependencies) ON provider_id, upstream_model, status FROM public.target_attempt_observations;


--
-- Name: stats_turn_nodes_scope_kind; Type: STATISTICS; Schema: public; Owner: -
--

CREATE STATISTICS public.stats_turn_nodes_scope_kind (ndistinct, dependencies) ON scope_id, kind, deleting FROM public.turn_nodes;


--
-- Name: interaction_observations_p20261229 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20261229 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20261230 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20261230 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20261231 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20261231 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270101 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270101 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270102 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270102 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270103 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270103 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270104 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270104 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270105 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270105 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: interaction_observations_p20270106 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.interaction_observations_p20270106 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_member();


--
-- Name: observation_events_p20261229 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20261229 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20261230 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20261230 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20261231 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20261231 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270101 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270101 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270102 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270102 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270103 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270103 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270104 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270104 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270105 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270105 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: observation_events_p20270106 observation_projection; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON public.observation_events_p20270106 FOR EACH ROW EXECUTE FUNCTION public.sync_observation_event_key();


--
-- Name: admin_sessions admin_sessions_identity_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.admin_sessions
    ADD CONSTRAINT admin_sessions_identity_id_fkey FOREIGN KEY (identity_id) REFERENCES public.admin_identity(singleton_id) ON DELETE CASCADE;


--
-- Name: agent_definition_configs agent_definition_configs_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.agent_definition_configs
    ADD CONSTRAINT agent_definition_configs_model_id_fkey FOREIGN KEY (model_id) REFERENCES public.models(id) ON DELETE SET NULL;


--
-- Name: api_keys api_keys_project_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.projects(id) ON DELETE RESTRICT;


--
-- Name: artifact_derivatives artifact_derivatives_derivative_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_derivatives
    ADD CONSTRAINT artifact_derivatives_derivative_artifact_id_fkey FOREIGN KEY (derivative_artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_derivatives artifact_derivatives_source_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_derivatives
    ADD CONSTRAINT artifact_derivatives_source_artifact_id_fkey FOREIGN KEY (source_artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: artifact_download_grants artifact_download_grants_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.artifact_download_grants
    ADD CONSTRAINT artifact_download_grants_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: contents contents_scope_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.contents
    ADD CONSTRAINT contents_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES public.content_scopes(id) ON DELETE RESTRICT;


--
-- Name: credential_custom_rules credential_custom_rules_project_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_custom_rules
    ADD CONSTRAINT credential_custom_rules_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.projects(id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: credential_mapping_reuses_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.credential_mapping_reuses_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_interactions_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_interactions_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: history_search_segments_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_search_segments_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: inference_run_observations_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.inference_run_observations_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261229 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261229
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261230 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261230
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261231 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261231
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270101 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270101
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270102 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270102
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270103 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270103
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270104 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270104
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270105 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270105
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270106 fk_obs_interaction_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270106
    ADD CONSTRAINT fk_obs_interaction_id FOREIGN KEY (partition_day, interaction_id) REFERENCES public.interaction_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261229 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261229
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261230 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261230
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261231 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261231
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270101 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270101
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270102 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270102
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270103 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270103
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270104 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270104
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270105 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270105
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270106 fk_obs_model_turn_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270106
    ADD CONSTRAINT fk_obs_model_turn_id FOREIGN KEY (partition_day, model_turn_id) REFERENCES public.model_turn_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261229 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261229
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261230 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261230
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261231 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261231
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270101 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270101
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270102 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270102
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270103 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270103
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270104 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270104
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270105 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270105
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270106 fk_obs_rejection_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270106
    ADD CONSTRAINT fk_obs_rejection_id FOREIGN KEY (partition_day, rejection_id) REFERENCES public.rejected_request_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261229 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261229
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261230 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261230
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20261231 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20261231
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270101 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270101
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270102 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270102
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270103 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270103
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270104 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270104
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270105 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270105
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: model_turn_observations_p20270106 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_turn_observations_p20270106
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261229 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261229
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261230 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261230
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20261231 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20261231
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270101 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270101
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270102 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270102
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270103 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270103
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270104 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270104
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270105 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270105
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_ephemeral_refs_p20270106 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_ephemeral_refs_p20270106
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261229 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261229
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261230 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261230
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20261231 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20261231
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270101 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270101
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270102 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270102
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270103 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270103
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270104 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270104
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270105 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270105
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_events_p20270106 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_events_p20270106
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261229 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261229
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261230 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261230
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20261231 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20261231
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270101 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270101
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270102 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270102
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270103 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270103
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270104 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270104
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270105 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270105
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_tail_sources_p20270106 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_tail_sources_p20270106
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261229 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261229
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261229(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261230 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261230
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261230(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20261231 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20261231
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20261231(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270101 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270101
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270101(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270102 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270102
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270102(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270103 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270103
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270103(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270104 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270104
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270104(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270105 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270105
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270105(partition_day, id) ON DELETE CASCADE;


--
-- Name: target_attempt_observations_p20270106 fk_obs_run_id; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.target_attempt_observations_p20270106
    ADD CONSTRAINT fk_obs_run_id FOREIGN KEY (partition_day, run_id) REFERENCES public.inference_run_observations_p20270106(partition_day, id) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20261229 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261229
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20261229(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20261230 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261230
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20261230(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20261231 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20261231
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20261231(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270101 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270101
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270101(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270102 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270102
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270102(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270103 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270103
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270103(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270104 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270104
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270104(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270105 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270105
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270105(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: observation_event_contents_p20270106 fk_obs_sequence; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.observation_event_contents_p20270106
    ADD CONSTRAINT fk_obs_sequence FOREIGN KEY (sequence, partition_day) REFERENCES public.observation_events_p20270106(sequence, partition_day) ON DELETE CASCADE;


--
-- Name: history_marker_contents history_marker_contents_content_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_marker_contents
    ADD CONSTRAINT history_marker_contents_content_id_fkey FOREIGN KEY (content_id) REFERENCES public.contents(id) ON DELETE RESTRICT;


--
-- Name: history_marker_contents history_marker_contents_reference_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.history_marker_contents
    ADD CONSTRAINT history_marker_contents_reference_fkey FOREIGN KEY (reference) REFERENCES public.history_markers(reference) ON DELETE CASCADE;


--
-- Name: model_backends model_backends_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_backends
    ADD CONSTRAINT model_backends_model_id_fkey FOREIGN KEY (model_id) REFERENCES public.models(id) ON DELETE CASCADE;


--
-- Name: model_backends model_backends_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_backends
    ADD CONSTRAINT model_backends_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE RESTRICT;


--
-- Name: model_backends model_backends_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.model_backends
    ADD CONSTRAINT model_backends_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE RESTRICT;


--
-- Name: native_compaction_sources native_compaction_sources_record_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compaction_sources
    ADD CONSTRAINT native_compaction_sources_record_id_fkey FOREIGN KEY (record_id) REFERENCES public.native_compactions(id) ON DELETE CASCADE;


--
-- Name: native_compaction_sources native_compaction_sources_source_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compaction_sources
    ADD CONSTRAINT native_compaction_sources_source_id_fkey FOREIGN KEY (source_id) REFERENCES public.native_compactions(id) ON DELETE RESTRICT;


--
-- Name: native_compaction_states native_compaction_states_record_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compaction_states
    ADD CONSTRAINT native_compaction_states_record_id_fkey FOREIGN KEY (record_id) REFERENCES public.native_compactions(id) ON DELETE CASCADE;


--
-- Name: native_compactions native_compactions_principal_atomic_checkpoint_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compactions
    ADD CONSTRAINT native_compactions_principal_atomic_checkpoint_id_fkey FOREIGN KEY (principal, atomic_checkpoint_id) REFERENCES public.vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE RESTRICT;


--
-- Name: native_compactions native_compactions_source_generation_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.native_compactions
    ADD CONSTRAINT native_compactions_source_generation_id_fkey FOREIGN KEY (source_generation_id) REFERENCES public.turn_nodes(id) ON DELETE RESTRICT;


--
-- Name: observation_event_contents observation_event_contents_content_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE public.observation_event_contents
    ADD CONSTRAINT observation_event_contents_content_id_fkey FOREIGN KEY (content_id) REFERENCES public.contents(id) ON DELETE RESTRICT;


--
-- Name: project_models project_models_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.project_models
    ADD CONSTRAINT project_models_model_id_fkey FOREIGN KEY (model_id) REFERENCES public.models(id) ON DELETE CASCADE;


--
-- Name: project_models project_models_project_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.project_models
    ADD CONSTRAINT project_models_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.projects(id) ON DELETE CASCADE;


--
-- Name: prompt_admissions prompt_admissions_principal_parent_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.prompt_admissions
    ADD CONSTRAINT prompt_admissions_principal_parent_id_fkey FOREIGN KEY (principal, parent_id) REFERENCES public.prompt_admissions(principal, id) ON DELETE RESTRICT;


--
-- Name: provider_account_holds provider_account_holds_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_account_holds
    ADD CONSTRAINT provider_account_holds_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_latest provider_allowance_latest_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_latest
    ADD CONSTRAINT provider_allowance_latest_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_reset_baselines provider_allowance_reset_baselines_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_reset_baselines
    ADD CONSTRAINT provider_allowance_reset_baselines_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_reset_requests provider_allowance_reset_requests_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_reset_requests
    ADD CONSTRAINT provider_allowance_reset_requests_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_samples provider_allowance_samples_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE public.provider_allowance_samples
    ADD CONSTRAINT provider_allowance_samples_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_samples_v2 provider_allowance_samples_v2_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE public.provider_allowance_samples_v2
    ADD CONSTRAINT provider_allowance_samples_v2_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_suspensions provider_allowance_suspensions_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_suspensions
    ADD CONSTRAINT provider_allowance_suspensions_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_allowance_suspensions provider_allowance_suspensions_provider_id_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_allowance_suspensions
    ADD CONSTRAINT provider_allowance_suspensions_provider_id_model_id_fkey FOREIGN KEY (provider_id, model_id) REFERENCES public.provider_models(provider_id, model_id) ON DELETE CASCADE;


--
-- Name: provider_model_cost_rules provider_model_cost_rules_provider_id_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_cost_rules
    ADD CONSTRAINT provider_model_cost_rules_provider_id_model_id_fkey FOREIGN KEY (provider_id, model_id) REFERENCES public.provider_models(provider_id, model_id) ON DELETE CASCADE;


--
-- Name: provider_model_fingerprints provider_model_fingerprints_provider_id_model_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_fingerprints
    ADD CONSTRAINT provider_model_fingerprints_provider_id_model_id_fkey FOREIGN KEY (provider_id, model_id) REFERENCES public.provider_models(provider_id, model_id) ON DELETE CASCADE;


--
-- Name: provider_model_sync_state provider_model_sync_state_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_model_sync_state
    ADD CONSTRAINT provider_model_sync_state_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_models provider_models_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_models
    ADD CONSTRAINT provider_models_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: provider_oauth_credentials provider_oauth_credentials_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.provider_oauth_credentials
    ADD CONSTRAINT provider_oauth_credentials_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: public_tool_executions public_tool_executions_marker_reference_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.public_tool_executions
    ADD CONSTRAINT public_tool_executions_marker_reference_fkey FOREIGN KEY (marker_reference) REFERENCES public.history_markers(reference) ON DELETE RESTRICT;


--
-- Name: tool_child_deliveries tool_child_deliveries_marker_reference_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tool_child_deliveries
    ADD CONSTRAINT tool_child_deliveries_marker_reference_fkey FOREIGN KEY (marker_reference) REFERENCES public.history_markers(reference) ON DELETE CASCADE;


--
-- Name: turn_node_compactions turn_node_compactions_node_pk_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_compactions
    ADD CONSTRAINT turn_node_compactions_node_pk_fkey FOREIGN KEY (node_pk) REFERENCES public.turn_nodes(node_pk) ON DELETE CASCADE;


--
-- Name: turn_node_compactions turn_node_compactions_record_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_compactions
    ADD CONSTRAINT turn_node_compactions_record_id_fkey FOREIGN KEY (record_id) REFERENCES public.native_compactions(id) ON DELETE RESTRICT;


--
-- Name: turn_node_contents turn_node_contents_node_pk_scope_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_contents
    ADD CONSTRAINT turn_node_contents_node_pk_scope_id_fkey FOREIGN KEY (node_pk, scope_id) REFERENCES public.turn_nodes(node_pk, scope_id) ON DELETE CASCADE;


--
-- Name: turn_node_contents turn_node_contents_scope_id_content_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_contents
    ADD CONSTRAINT turn_node_contents_scope_id_content_id_fkey FOREIGN KEY (scope_id, content_id) REFERENCES public.contents(scope_id, id) ON DELETE RESTRICT;


--
-- Name: turn_node_markers turn_node_markers_node_pk_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_markers
    ADD CONSTRAINT turn_node_markers_node_pk_fkey FOREIGN KEY (node_pk) REFERENCES public.turn_nodes(node_pk) ON DELETE CASCADE;


--
-- Name: turn_node_markers turn_node_markers_reference_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_markers
    ADD CONSTRAINT turn_node_markers_reference_fkey FOREIGN KEY (reference) REFERENCES public.history_markers(reference) ON DELETE RESTRICT;


--
-- Name: turn_node_redaction_mappings turn_node_redaction_mappings_node_pk_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_redaction_mappings
    ADD CONSTRAINT turn_node_redaction_mappings_node_pk_fkey FOREIGN KEY (node_pk) REFERENCES public.turn_nodes(node_pk) ON DELETE CASCADE;


--
-- Name: turn_node_redaction_mappings turn_node_redaction_mappings_reference_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_node_redaction_mappings
    ADD CONSTRAINT turn_node_redaction_mappings_reference_fkey FOREIGN KEY (reference) REFERENCES public.reversible_redaction_mappings(reference) ON DELETE RESTRICT;


--
-- Name: turn_nodes turn_nodes_atomic_checkpoint_principal_atomic_checkpoint_i_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_atomic_checkpoint_principal_atomic_checkpoint_i_fkey FOREIGN KEY (atomic_checkpoint_principal, atomic_checkpoint_id) REFERENCES public.vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE SET NULL;


--
-- Name: turn_nodes turn_nodes_parent_pk_scope_id_kind_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_parent_pk_scope_id_kind_fkey FOREIGN KEY (parent_pk, scope_id, kind) REFERENCES public.turn_nodes(node_pk, scope_id, kind) DEFERRABLE INITIALLY DEFERRED;


--
-- Name: turn_nodes turn_nodes_scope_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.turn_nodes
    ADD CONSTRAINT turn_nodes_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES public.content_scopes(id) ON DELETE RESTRICT;


--
-- Name: vendor_atomic_cells vendor_atomic_cells_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_cells
    ADD CONSTRAINT vendor_atomic_cells_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: vendor_atomic_checkpoint_cells vendor_atomic_checkpoint_cells_principal_checkpoint_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_checkpoint_cells
    ADD CONSTRAINT vendor_atomic_checkpoint_cells_principal_checkpoint_id_fkey FOREIGN KEY (principal, checkpoint_id) REFERENCES public.vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE CASCADE;


--
-- Name: vendor_atomic_checkpoint_cells vendor_atomic_checkpoint_cells_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_checkpoint_cells
    ADD CONSTRAINT vendor_atomic_checkpoint_cells_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: vendor_atomic_journal_nodes vendor_atomic_journal_nodes_content_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_journal_nodes
    ADD CONSTRAINT vendor_atomic_journal_nodes_content_id_fkey FOREIGN KEY (content_id) REFERENCES public.contents(id) ON DELETE RESTRICT;


--
-- Name: vendor_atomic_journal_pins vendor_atomic_journal_pins_node_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_journal_pins
    ADD CONSTRAINT vendor_atomic_journal_pins_node_id_fkey FOREIGN KEY (node_id) REFERENCES public.vendor_atomic_journal_nodes(node_id) ON DELETE CASCADE;


--
-- Name: vendor_atomic_provider_fences vendor_atomic_provider_fences_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_atomic_provider_fences
    ADD CONSTRAINT vendor_atomic_provider_fences_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: vendor_plugin_catalogs vendor_plugin_catalogs_source_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_plugin_catalogs
    ADD CONSTRAINT vendor_plugin_catalogs_source_id_fkey FOREIGN KEY (source_id) REFERENCES public.vendor_plugin_sources(id) ON DELETE CASCADE;


--
-- Name: vendor_private_state vendor_private_state_provider_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.vendor_private_state
    ADD CONSTRAINT vendor_private_state_provider_id_fkey FOREIGN KEY (provider_id) REFERENCES public.providers(id) ON DELETE CASCADE;


--
-- Name: worker_credentials worker_credentials_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_credentials
    ADD CONSTRAINT worker_credentials_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_enrollment_tokens worker_enrollment_tokens_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_enrollment_tokens
    ADD CONSTRAINT worker_enrollment_tokens_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_model_download_jobs worker_model_download_jobs_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_model_download_jobs
    ADD CONSTRAINT worker_model_download_jobs_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_models worker_models_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_models
    ADD CONSTRAINT worker_models_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_replica_routes worker_replica_routes_replica_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_replica_routes
    ADD CONSTRAINT worker_replica_routes_replica_id_fkey FOREIGN KEY (replica_id) REFERENCES public.replica_leases(replica_id) ON DELETE CASCADE;


--
-- Name: worker_replica_routes worker_replica_routes_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_replica_routes
    ADD CONSTRAINT worker_replica_routes_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_telemetry_buckets worker_telemetry_buckets_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE public.worker_telemetry_buckets
    ADD CONSTRAINT worker_telemetry_buckets_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- Name: worker_telemetry_gpu_buckets worker_telemetry_gpu_buckets_worker_id_bucket_start_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE public.worker_telemetry_gpu_buckets
    ADD CONSTRAINT worker_telemetry_gpu_buckets_worker_id_bucket_start_fkey FOREIGN KEY (worker_id, bucket_start) REFERENCES public.worker_telemetry_buckets(worker_id, bucket_start) ON DELETE CASCADE;


--
-- Name: worker_transfer_grants worker_transfer_grants_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_transfer_grants
    ADD CONSTRAINT worker_transfer_grants_artifact_id_fkey FOREIGN KEY (artifact_id) REFERENCES public.artifacts(id) ON DELETE CASCADE;


--
-- Name: worker_transfer_grants worker_transfer_grants_result_artifact_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_transfer_grants
    ADD CONSTRAINT worker_transfer_grants_result_artifact_id_fkey FOREIGN KEY (result_artifact_id) REFERENCES public.artifacts(id) ON DELETE SET NULL;


--
-- Name: worker_transfer_grants worker_transfer_grants_worker_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.worker_transfer_grants
    ADD CONSTRAINT worker_transfer_grants_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.workers(id) ON DELETE CASCADE;


--
-- PostgreSQL database dump complete
--


