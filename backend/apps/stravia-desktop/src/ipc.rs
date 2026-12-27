// build.rs 与库分别展开同一份命令路径；Tauri 的 IPC 名称取路径最后一段。
macro_rules! desktop_commands {
    ($consumer:ident) => {
        $consumer! {
            startup::get_desktop_startup_state,
            commands::get_legacy_backup_notice,
            commands::delete_legacy_backup,
            commands::export_migration_report,
            startup::restart_desktop,
            startup::exit_desktop,
            startup::open_desktop_logs,
            commands::get_admin_session,
            cli_approval::get_cli_approval,
            cli_approval::decide_cli_approval,
            commands::reset_provider_allowance,
            commands::get_server_port,
            commands::get_desktop_port_state,
            commands::set_desktop_fixed_port,
            commands::recheck_desktop_fixed_port,
            commands::set_desktop_external_access,
            commands::get_desktop_client_settings,
            commands::set_desktop_launch_at_login,
            commands::set_desktop_silent_start,
            commands::plan_connect_client,
            commands::apply_connect_client,
            commands::set_desktop_locale,
            product_update::get_desktop_update_state,
            product_update::download_product_update,
            product_update::install_product_update,
            worker_sidecar::commands::get_desktop_worker_state,
            worker_sidecar::commands::enable_desktop_worker,
            worker_sidecar::commands::disable_desktop_worker,
            worker_sidecar::commands::restart_desktop_worker,
            worker_sidecar::commands::pick_desktop_worker_path,
            worker_sidecar::commands::open_desktop_worker_logs,
            worker_sidecar::commands::check_desktop_worker_core_update,
            worker_sidecar::commands::install_desktop_worker_core_update,
            worker_sidecar::commands::import_desktop_worker_offline_package,
            worker_sidecar::commands::migrate_desktop_worker_runtime_root,
            worker_sidecar::commands::purge_desktop_worker_storage,
        }
    };
}

macro_rules! command_names {
    ($($module:ident :: $name:ident $(:: $nested:ident)?,)*) => {
        &[$(command_names!(@last $name $($nested)?)),*]
    };
    (@last $name:ident) => { stringify!($name) };
    (@last $module:ident $name:ident) => { stringify!($name) };
}

/// 桌面宿主传给 `tauri_build::AppManifest::commands` 的原生命令列表。
pub const DESKTOP_COMMANDS: &[&str] = desktop_commands!(command_names);

#[cfg(test)]
#[test]
fn local_main_capability_grants_each_desktop_command_once() {
    let capability: serde_json::Value =
        serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
    assert_eq!(capability["windows"], serde_json::json!(["main"]));
    assert_eq!(capability["local"], true);
    assert!(capability.get("remote").is_none());
    let mut actual: Vec<_> = capability["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str()?.strip_prefix("allow-"))
        .map(|name| name.replace('-', "_"))
        .collect();
    let mut expected = DESKTOP_COMMANDS.to_vec();
    actual.sort();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    assert!(expected.contains(&"reset_provider_allowance"));
    assert!(expected.windows(2).all(|pair| pair[0] != pair[1]));
}
