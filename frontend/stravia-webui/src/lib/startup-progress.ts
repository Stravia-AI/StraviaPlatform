import * as m from '#lib/paraglide/messages.js'

export interface StartupProgress {
  phase: string
  label: string
  completed: number
  total: number | null
}

export function startupPhaseLabel(progress: StartupProgress): string {
  switch (progress.phase) {
    case 'data_directory':
      return m.desktop_startup_stage_data_directory()
    case 'database_upgrade':
      return m.desktop_startup_stage_database_upgrade()
    case 'upgrade_preflight':
      return m.startup_phase_upgrade_preflight()
    case 'upgrade_copy_backup':
      return m.startup_phase_upgrade_copy_backup()
    case 'upgrade_sqlite_schema':
      return m.startup_phase_upgrade_sqlite_schema()
    case 'upgrade_pg_init':
      return m.startup_phase_upgrade_pg_init()
    case 'upgrade_fts_export':
      return m.startup_phase_upgrade_fts_export()
    case 'upgrade_load':
      return m.startup_phase_upgrade_load()
    case 'upgrade_index':
      return m.startup_phase_upgrade_index()
    case 'upgrade_validate_fk':
      return m.startup_phase_upgrade_validate_fk()
    case 'upgrade_analyze':
      return m.startup_phase_upgrade_analyze()
    case 'upgrade_import':
      return m.startup_phase_upgrade_import()
    case 'upgrade_verify':
      return m.startup_phase_upgrade_verify()
    case 'upgrade_cutover':
      return m.startup_phase_upgrade_cutover()
    case 'gateway':
      return m.desktop_startup_stage_gateway()
    case 'session':
      return m.startup_phase_session()
    case 'http':
      return m.desktop_startup_stage_http()
    case 'desktop':
      return m.desktop_startup_stage_desktop()
    case 'storage_connect':
      return m.startup_phase_storage_connect()
    case 'migration_validate':
      return m.startup_phase_migration_validate()
    case 'history_schema':
      return m.startup_phase_history_schema()
    case 'history_data':
      return m.startup_phase_history_data()
    case 'history_index':
      return m.startup_phase_history_index()
    case 'debug_manifests':
      return m.startup_phase_debug_manifests()
    case 'observation_schema':
      return m.startup_phase_observation_schema()
    case 'observation_data':
      return m.startup_phase_observation_data()
    case 'project_key_usage':
      return m.startup_phase_project_key_usage()
    case 'api_key_ownership':
      return m.startup_phase_api_key_ownership()
    case 'usage_backfill':
      return m.startup_phase_usage_backfill()
    case 'model_pinning':
      return m.startup_phase_model_pinning()
    case 'credential_cleanup':
      return m.startup_phase_credential_cleanup()
    case 'credential_expiry':
      return m.startup_phase_credential_expiry()
    case 'content_store':
      return m.startup_phase_content_store()
    case 'retention_data':
      return m.startup_phase_retention_data()
    case 'provider_config_upgrade':
      return m.startup_phase_provider_config_upgrade()
    case 'schema_migrations':
      return m.startup_phase_schema_migrations()
    case 'migration_verify':
      return m.startup_phase_migration_verify()
    case 'gateway_initialize':
      return m.startup_phase_gateway_initialize()
    default:
      return progress.label
  }
}
