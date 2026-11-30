use crate::config::{Associations, Event};
use crate::event_reader::EventReader;
use crate::virtual_devices::VirtualDevices;
use crate::Config;
use evdev::{Device, EventStream};
use std::{env, path::Path, process::Command, sync::Arc};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;

#[derive(Debug, Default, Eq, PartialEq, Hash, Clone)]
pub enum Client {
    #[default]
    Default,
    Class(String),
}

#[derive(Clone)]
pub enum Server {
    Connected(String),
    Unsupported,
    Failed,
}

#[derive(Clone)]
pub struct Environment {
    pub user: Result<String, env::VarError>,
    pub sudo_user: Result<String, env::VarError>,
    pub server: Server,
}

/// Variables that describe the graphical session.  Makima reinitializes when one of them changes
/// in the systemd user environment, as when a session starts or ends.
const SESSION_VARIABLES: [&str; 4] = [
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "WAYLAND_DISPLAY",
    "DISPLAY",
];

/// Interval between two reads of the systemd user environment.  The user manager does not signal
/// changes to its environment, so Makima reads it again to notice a session that starts or ends.
const SESSION_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Variables set on the process at startup, which take precedence over the systemd user
/// environment.
type ProcessVariables = std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>;

pub async fn start_monitoring_udev(config_files: Vec<Config>, mut tasks: Vec<JoinHandle<()>>) {
    let process_variables = get_process_variables();
    let mut session = get_session(&process_variables);
    let mut environment = set_environment();
    launch_tasks(&config_files, &mut tasks, environment.clone());
    let mut monitor = tokio_udev::AsyncMonitorSocket::new(
        tokio_udev::MonitorBuilder::new()
            .unwrap()
            .match_subsystem(std::ffi::OsStr::new("input"))
            .unwrap()
            .listen()
            .unwrap(),
    )
    .unwrap();
    let mut session_check = tokio::time::interval_at(
        tokio::time::Instant::now() + SESSION_CHECK_INTERVAL,
        SESSION_CHECK_INTERVAL,
    );
    loop {
        let reinitialize = tokio::select! {
            event = monitor.next() => match event {
                Some(Ok(event)) => is_mapped(&event.device(), &config_files),
                _ => break,
            },
            _ = session_check.tick() => {
                let current_session = get_session(&process_variables);
                if current_session != session {
                    session = current_session;
                    environment = set_environment();
                    true
                } else {
                    false
                }
            }
        };
        if reinitialize {
            println!("---------------------\n\nReinitializing...\n");
            for task in &tasks {
                task.abort();
            }
            tasks.clear();
            launch_tasks(&config_files, &mut tasks, environment.clone())
        }
    }
}

pub fn launch_tasks(
    config_files: &Vec<Config>,
    tasks: &mut Vec<JoinHandle<()>>,
    environment: Environment,
) {
    let modifiers: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Default::default()));
    let modifier_was_activated: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
    let user_has_access = match Command::new("groups").output() {
        Ok(groups)
            if std::str::from_utf8(&groups.stdout.as_slice())
                .unwrap()
                .contains("input") =>
        {
            println!("Evdev permissions available.\nScanning for event devices with a matching config file...\n");
            true
        }
        Ok(groups)
            if std::str::from_utf8(&groups.stdout.as_slice())
                .unwrap()
                .contains("root") =>
        {
            println!("Root permissions available.\nScanning for event devices with a matching config file...\n");
            true
        }
        Ok(_) => {
            println!("Warning: user has no access to event devices, Makima might not be able to detect all connected devices.\n\
                    Note: Run Makima with 'sudo -E makima' or as a system service. Refer to the docs for more info. Continuing...\n");
            false
        }
        Err(_) => {
            println!(
                "Warning: unable to determine if user has access to event devices. Continuing...\n"
            );
            false
        }
    };
    let devices: evdev::EnumerateDevices = evdev::enumerate();
    let mut devices_found = 0;
    for device in devices {
        let mut config_list: Vec<Config> = Vec::new();
        for mut config in config_files.clone() {
            let split_config_name = config.name.split("::").collect::<Vec<&str>>();
            let associated_device_name = split_config_name[0];
            if associated_device_name == device.1.name().unwrap().replace("/", "") {
                let (window_class, layout) = match split_config_name.len() {
                    1 => (Client::Default, 0),
                    2 => {
                        if let Ok(layout) = split_config_name[1].parse::<u16>() {
                            (Client::Default, layout)
                        } else {
                            (Client::Class(split_config_name[1].to_string()), 0)
                        }
                    }
                    3 => {
                        if let Ok(layout) = split_config_name[1].parse::<u16>() {
                            (Client::Class(split_config_name[2].to_string()), layout)
                        } else if let Ok(layout) = split_config_name[2].parse::<u16>() {
                            (Client::Class(split_config_name[1].to_string()), layout)
                        } else {
                            println!("Warning: unable to parse layout number in {}, treating it as default.", config.name);
                            (Client::Default, 0)
                        }
                    }
                    _ => {
                        println!("Warning: too many arguments in config file name {}, treating it as default.", config.name);
                        (Client::Default, 0)
                    }
                };
                config.associations.client = window_class;
                config.associations.layout = layout;
                config_list.push(config.clone());
            };
        }
        if config_list.len() > 0
            && !config_list
                .iter()
                .any(|x| x.associations == Associations::default())
        {
            config_list.push(Config::new_empty(device.1.name().unwrap().replace("/", "")));
        }
        let event_device = device.0.as_path().to_str().unwrap().to_string();
        if config_list.len() != 0 {
            let stream = Arc::new(Mutex::new(get_event_stream(
                Path::new(&event_device),
                config_list.clone(),
            )));
            let virt_dev = Arc::new(Mutex::new(VirtualDevices::new(device.1)));
            let reader = EventReader::new(
                config_list.clone(),
                virt_dev,
                stream,
                modifiers.clone(),
                modifier_was_activated.clone(),
                environment.clone(),
            );
            tasks.push(tokio::spawn(start_reader(reader)));
            devices_found += 1
        }
    }
    if devices_found == 0 && !user_has_access {
        println!("No matching devices found.\nNote: make sure that your user has access to event devices.\n");
    } else if devices_found == 0 && user_has_access {
        println!("No matching devices found.\nNote: double-check that your device and its associated config file have the same name, as reported by 'evtest'.\n");
    }
}

pub async fn start_reader(reader: EventReader) {
    reader.start().await;
}

/// Returns the variables set on the process at startup, or `None` if Makima can't inherit the
/// user environment.  `DBUS_SESSION_BUS_ADDRESS` counts as set at startup, since it is set here
/// for a user that lacks it.
fn get_process_variables() -> Option<ProcessVariables> {
    if env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
        let uid = Command::new("sh").arg("-c").arg("id -u").output().unwrap();
        let uid_number = std::str::from_utf8(uid.stdout.as_slice()).unwrap().trim();
        if uid_number != "0" {
            let bus_address = format!("unix:path=/run/user/{}/bus", uid_number);
            env::set_var("DBUS_SESSION_BUS_ADDRESS", bus_address);
        } else {
            println!("Warning: unable to inherit user environment.\n\
                    Launch Makima with 'sudo -E makima' or make sure that your systemd unit is running with the 'User=<username>' parameter.\n");
            return None;
        }
    }
    Some(env::vars_os().collect())
}

/// Copies the user environment again, if Makima inherits it, and returns the values of
/// `SESSION_VARIABLES`.
fn get_session(process_variables: &Option<ProcessVariables>) -> Vec<Option<std::ffi::OsString>> {
    if let Some(process_variables) = process_variables {
        copy_variables(process_variables);
    }
    SESSION_VARIABLES.iter().map(env::var_os).collect()
}

fn set_environment() -> Environment {
    let session_type = match (env::var("XDG_SESSION_TYPE"), env::var("WAYLAND_DISPLAY")) {
        (Err(env::VarError::NotPresent), Ok(_)) => Ok(String::from("wayland")),
        (session_type, _) => session_type,
    };

    let supported_compositors = vec!["Hyprland", "sway", "KDE", "niri"]
        .into_iter()
        .map(|str| String::from(str))
        .collect::<Vec<String>>();
    let (x11, wayland) = (String::from("x11"), String::from("wayland"));
    let server: Server = match (session_type, env::var("XDG_CURRENT_DESKTOP")) {
        (Ok(session), Ok(desktop))
            if session == wayland && supported_compositors.contains(&desktop) =>
        {
            let server = 'a: {
                if desktop == String::from("KDE") {
                    if let Err(_) = Command::new("kdotool").output() {
                        println!(
                            "Running on KDE but kdotool doesn't seem to be installed.\n\
                                Won't be able to change bindings according to the active window.\n"
                        );
                        break 'a Server::Unsupported;
                    }
                }
                println!("Running on {}, per application bindings enabled.", desktop);
                Server::Connected(desktop)
            };
            server
        }
        (Ok(session), Ok(desktop)) if session == wayland => {
            println!("Warning: unsupported compositor: {}, won't be able to change bindings according to the active window.\n\
                    Currently supported desktops: Hyprland, Sway, Niri, Plasma/KWin, X11.\n", desktop);
            Server::Unsupported
        }
        (Ok(session), _) if session == x11 => {
            println!("Running on X11, per application bindings enabled.");
            Server::Connected(session)
        }
        (Ok(session), Err(_)) if session == wayland => {
            println!("Warning: unable to retrieve the current desktop based on XDG_CURRENT_DESKTOP env var.\n\
                    Won't be able to change bindings according to the active window.\n");
            Server::Unsupported
        }
        (Err(_), _) => {
            println!("Warning: unable to retrieve the session type based on XDG_SESSION_TYPE or WAYLAND_DISPLAY env vars.\n\
                    Won't be able to change bindings according to the active window until a graphical session exports them to the systemd user environment.\n");
            Server::Failed
        }
        _ => Server::Failed,
    };

    Environment {
        user: env::var("USER"),
        sudo_user: env::var("SUDO_USER"),
        server,
    }
}

/// Sets the process environment to the variables set at startup, plus those of the systemd user
/// environment that were not set at startup.  `PATH` gets the directories of both, those of the
/// user environment first.  Variables copied by an earlier call that the user environment no
/// longer has, such as those of a session that ended, are removed.
fn copy_variables(process_variables: &ProcessVariables) {
    let command = Command::new("sh")
        .arg("-c")
        .arg("systemctl --user show-environment")
        .output()
        .unwrap();
    let vars = std::str::from_utf8(command.stdout.as_slice())
        .unwrap()
        .split("\n")
        .collect::<Vec<&str>>();
    let mut variables = process_variables.clone();
    for var in vars {
        if let Some((variable, value)) = var.split_once("=") {
            match process_variables.get(std::ffi::OsStr::new(variable)) {
                None => {
                    variables.insert(variable.into(), value.into());
                }
                Some(path) if variable == "PATH" => {
                    let mut paths = std::ffi::OsString::from(value);
                    paths.push(":");
                    paths.push(path);
                    variables.insert(variable.into(), paths);
                }
                Some(_) => {}
            }
        }
    }
    for (variable, _) in env::vars_os() {
        if !variables.contains_key(&variable) {
            env::remove_var(variable);
        }
    }
    for (variable, value) in variables {
        if env::var_os(&variable).as_ref() != Some(&value) {
            env::set_var(variable, value);
        }
    }
}

pub fn get_event_stream(path: &Path, config: Vec<Config>) -> EventStream {
    let mut device: Device = Device::open(path).expect("Couldn't open device path.");
    match config
        .iter()
        .find(|&x| x.associations == Associations::default())
        .unwrap()
        .settings
        .get("GRAB_DEVICE")
    {
        Some(value) => {
            if value == &true.to_string() {
                device
                    .grab()
                    .expect("Unable to grab device. Is another instance of Makima running?")
            }
        }
        None => device
            .grab()
            .expect("Unable to grab device. Is another instance of Makima running?"),
    }
    let stream: EventStream = device.into_event_stream().unwrap();
    return stream;
}

pub fn is_mapped(udev_device: &tokio_udev::Device, config_files: &Vec<Config>) -> bool {
    match udev_device.devnode() {
        Some(devnode) => {
            let evdev_devices: evdev::EnumerateDevices = evdev::enumerate();
            for evdev_device in evdev_devices {
                for config in config_files {
                    if config
                        .name
                        .contains(&evdev_device.1.name().unwrap().to_string().replace("/", ""))
                        && devnode.to_path_buf() == evdev_device.0
                    {
                        return true;
                    }
                }
            }
        }
        _ => return false,
    }
    return false;
}
