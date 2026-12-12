#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod airdrop_driver;
#[cfg(target_os = "linux")]
mod awake;
#[cfg(target_os = "linux")]
mod recap_driver;
#[cfg(target_os = "linux")]
mod relay;
#[cfg(target_os = "linux")]
mod settings_window;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(target_os = "linux")]
mod wayland;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(exit) = mochi_airdrop::guard::intercept() {
        return exit;
    }
    const USAGE: &str = "Usage: mochi-native [--tray] [--side-by-side] [--airdrop-panel | --airdrop-control] [--smoke-test | --relay-dir PRIVATE_DIR [--record-history] | --airdrop-status]\n       mochi-native --settings";
    let mut args = std::env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(target_os = "linux")]
    if let [arg] = args.as_slice()
        && (arg == "--settings" || arg == "--settings-smoke-test")
    {
        return exit(settings_window::run(arg == "--settings-smoke-test"));
    }
    let take = |args: &mut Vec<_>, flag: &str| {
        args.iter()
            .position(|arg| arg == flag)
            .map(|index| args.remove(index))
            .is_some()
    };
    let side_by_side = take(&mut args, "--side-by-side");
    let tray = take(&mut args, "--tray");
    let record_history = take(&mut args, "--record-history");
    let airdrop_panel = take(&mut args, "--airdrop-panel");
    let airdrop_control = take(&mut args, "--airdrop-control");
    if airdrop_panel && airdrop_control {
        eprintln!("{USAGE}");
        return std::process::ExitCode::FAILURE;
    }
    let air_ui = (airdrop_panel || airdrop_control).then_some(airdrop_control);
    let (smoke, relay_dir, airdrop_status) = match args.as_slice() {
        [] => (false, None, false),
        [arg] if arg == "--smoke-test" => (true, None, false),
        [arg] if arg == "--airdrop-status" => (false, None, true),
        [arg, dir] if arg == "--relay-dir" => (false, Some(std::path::Path::new(dir)), false),
        [arg] if arg == "--help" || arg == "-h" => {
            println!(
                "{USAGE}\n       mochi-native --airdrop-guard-check\nNative Rust Wayland preview."
            );
            return std::process::ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if record_history && relay_dir.is_none() {
        eprintln!("Mochi: --record-history requires an isolated --relay-dir.");
        return std::process::ExitCode::FAILURE;
    }
    #[cfg(target_os = "linux")]
    let result = if airdrop_status {
        print_airdrop_status()
    } else {
        mochi_airdrop::guard::enable_for_current_process()
            .map_err(Into::into)
            .and_then(|()| {
                wayland::run(smoke, relay_dir, side_by_side, air_ui, tray, record_history)
            })
    };
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), Box<dyn std::error::Error>> = {
        let _ = (smoke, relay_dir, airdrop_status, side_by_side, air_ui, tray);
        Err("the native preview currently needs Linux with Wayland layer-shell".into())
    };
    exit(result)
}

fn exit(result: Result<(), Box<dyn std::error::Error>>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Mochi: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn print_airdrop_status() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let status = runtime.block_on(mochi_airdrop::status())?;
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}
