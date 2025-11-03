use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use clap::Parser;
use itertools::Itertools;
use kanata_vk_agent::{
    kanata::Kanata,
    util::vk,
    watch::{frontmost_app_bundle_id, input_source, watch},
};
use log::{debug, LevelFilter};
use serde::{Deserialize, Serialize};
use simplelog::{ColorChoice, CombinedLogger, ConfigBuilder, TermLogger, TerminalMode};
use std::collections::HashMap;
use tokio::sync::{
    watch::{channel, Receiver, Sender},
    Mutex,
};

/// Control kanata virtual keys while observing frontmost app and input source on macOS
///
/// Example: kanata-vk-agent -p 5829 -b com.apple.Safari,org.mozilla.firefox -i com.apple.keylayout.ABC,com.apple.inputmethod.Korean.2SetKorean
#[derive(Parser, Debug)]
#[command(version, about)]
pub struct Args {
    /// Log level
    #[arg(short, long, value_enum, default_value_t)]
    pub log_level: LogLevel,

    /// TCP port number of kanata
    #[arg(short, long, value_parser = clap::value_parser!(u16).range(1..), default_value_t = 5829)]
    pub port: u16,

    /// Bundle Identifiers, each of which is the name of a virtual key.
    #[arg(short, long, use_value_delimiter = true)]
    pub bundle_ids: Vec<String>,

    /// Input Source Identifiers, each of which is the name of a virtual key.
    #[arg(short, long, use_value_delimiter = true)]
    pub input_source_ids: Vec<String>,
    #[arg(short, long)]
    pub extra_command_mapping: Option<String>,
    /// Just print the app's bundle id or input source id when the frontmost app and input source change. In this mode, it will not connect to kanata.
    #[arg(short, long)]
    pub find_id_mode: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct CommandMap {
    command: String,
    mappings: Option<HashMap<String, String>>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct CommandMapping {
    #[serde(flatten)]
    pub app_ids: HashMap<String, HashMap<String, CommandMap>>,
}

impl CommandMapping {
    pub fn get_command_map(&self) -> Vec<String> {
        self.app_ids
            .iter()
            .flat_map(move |(k, v)| {
                v.iter().map(move |(ka, v)| {
                    if let Some(maps) = &v.mappings {
                        maps.iter()
                            .map(move |(mk, _)| format!("{}.{}.{}", k, ka, mk))
                            .collect()
                    } else {
                        vec![format!("{}.{}", k, ka)]
                    }
                })
            })
            .flatten()
            .collect_vec()
    }
}

#[derive(clap::ValueEnum, Default, Clone, Debug)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

pub fn init_logger(args: &Args) {
    let mut config = ConfigBuilder::new();
    if let Err(e) = config.set_time_offset_to_local() {
        eprintln!("WARNING: failed to set logger timezone to local: {e:?}");
    };
    CombinedLogger::init(vec![TermLogger::new(
        match args.log_level {
            LogLevel::Off => LevelFilter::Off,
            LogLevel::Error => LevelFilter::Error,
            LogLevel::Warn => LevelFilter::Warn,
            LogLevel::Info => LevelFilter::Info,
            LogLevel::Debug => LevelFilter::Debug,
            LogLevel::Trace => LevelFilter::Trace,
        },
        config.build(),
        TerminalMode::Mixed,
        ColorChoice::Auto,
    )])
    .expect("init logger");
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    init_logger(&args);
    debug!("args: {:?}", args);

    let (app_tx, app_rx) = channel(frontmost_app_bundle_id().unwrap());
    let (input_source_tx, input_source_rx) = channel(input_source());

    let handle = if args.find_id_mode {
        tokio::spawn(async move { find_id(app_rx, input_source_rx).await })
    } else {
        let kanata = Arc::new(Mutex::new(Kanata::new(args.port)));
        let command_mapping =
            if let Some(extra_command_mapping) = args.extra_command_mapping.as_ref() {
                tokio::fs::read_to_string(extra_command_mapping)
                    .await
                    .map_err(|e| e.into())
                    .and_then(|s| Ok::<_, anyhow::Error>(toml::from_str::<CommandMapping>(&s)?))
                    .map_err(|e| debug!("error {e:?}"))
                    .ok()
            } else {
                None
            };
        if let Some(cm) = command_mapping {
            debug!("Extra Command Mapping: {cm:?}");
            let app_rx = app_rx.clone();
            let kanata = kanata.clone();
            tokio::spawn(async move { command_vk(app_rx, cm, kanata).await });
        }

        tokio::spawn(async move {
            vk_agent(
                args.bundle_ids,
                args.input_source_ids,
                kanata,
                app_rx,
                input_source_rx,
            )
            .await
        })
    };

    let app_fn = move |bundle_id: String| {
        app_tx.send(bundle_id).unwrap();
    };
    let input_source_fn = move |input_source: String| {
        input_source_tx.send(input_source).unwrap();
    };
    watch(app_fn, input_source_fn);

    handle.await.unwrap();
}

async fn find_id(mut app_rx: Receiver<String>, mut input_source_rx: Receiver<String>) {
    let mut current_app = frontmost_app_bundle_id().unwrap();
    println!("Frontmost App Bundle ID: {current_app}");

    let mut current_input_source = input_source();
    println!("Input Source ID: {current_input_source}");

    loop {
        tokio::select! {
            _ = app_rx.changed() => {
                let new_app = app_rx.borrow().clone();
                if current_app == new_app {
                    continue;
                }
                println!("Frontmost App Bundle ID: {new_app}");
                current_app = new_app;
            }
            _ = input_source_rx.changed() => {
                let new_input_source = input_source_rx.borrow().clone();
                if current_input_source == new_input_source {
                    continue;
                }
                println!("Input Source ID: {new_input_source}");
                current_input_source = new_input_source;
            }
        }
    }
}

macro_rules! write_error {
    ($v:expr) => {
        match $v {
            Ok(v) => v,
            Err(e) => {
                debug!("Error: {}", e);
                continue;
            }
        }
    };
}

enum CommandValue {
    Single(String, bool),
    Mapped(String),
}

async fn command_vk(
    mut app_vk: Receiver<String>,
    command_mappings: CommandMapping,
    kanata: std::sync::Arc<tokio::sync::Mutex<Kanata>>,
) {
    {
        let mappings = command_mappings.get_command_map();
        debug!("Command Mappings Vks: {mappings:?}");
        let mut kanata = kanata.lock().await;
        kanata.init_vks(&mappings, &None);
    }
    let mut app = None;
    let mut command_map = None;
    let mut command_state = HashMap::<String, CommandValue>::new();

    loop {
        // if app changed, update app and command_map, if app didn't change, fallthrough, if command_map for app is None, continue
        if app_vk.changed().await.is_ok() {
            debug!("App changed: {:?}", app_vk.borrow().clone());
            let new_app = app_vk.borrow().clone();
            if app.as_ref() != Some(&new_app) {
                app = Some(new_app.clone());
                command_map = command_mappings.app_ids.get(&new_app);
            }
        }
        let command_map = match command_map {
            Some(cm) => cm,
            None => continue,
        };

        loop {
            if app_vk.has_changed().is_ok_and(|x| x) {
                let mut kanata = kanata.lock().await;
                for (_, value) in command_state.drain() {
                    match value {
                        CommandValue::Single(key, state) if state => {
                            kanata.release_vk(&key);
                        }
                        CommandValue::Mapped(vk) => {
                            kanata.release_vk(&vk);
                        }
                        _ => {}
                    }
                }
                break;
            }
            let app = if let Some(app) = &app {
                app
            } else {
                break;
            };

            for (command_key, map) in command_map {
                let command = &map.command;

                let mut process_a = tokio::process::Command::new("sh");
                let command_process = process_a.arg("-c").arg(command);

                match &map.mappings {
                    Some(mappings) => {
                        let res = write_error!(command_process.output().await);
                        debug!(
                            "Error status for command: {} -> {}",
                            command,
                            String::from_utf8_lossy(&res.stderr)
                        );
                        match res.stdout {
                            ref output if output.is_empty() => {
                                debug!("Empty output for command: {}", command);
                                if let Some(CommandValue::Mapped(vk)) =
                                    command_state.get(command_key)
                                {
                                    let mut kanata = kanata.lock().await;
                                    kanata.release_vk(&vk);
                                    command_state.remove(command_key);
                                }
                            }
                            ref output => {
                                let output_str = String::from_utf8_lossy(output).trim().to_string();
                                debug!("Output for command: {} -> {}", command, output_str);
                                if let Some(mapped_key) = mappings.get(&output_str) {
                                    debug!(
                                        "Mapped output for command: {} -> {}",
                                        command, mapped_key
                                    );
                                    let new_key = format!("{}.{}.{}", app, command_key, mapped_key);
                                    let res = CommandValue::Mapped(new_key.clone());
                                    match command_state.get(command_key) {
                                        Some(CommandValue::Mapped(vk)) if vk == &new_key => {}
                                        el => {
                                            let mut kanata = kanata.lock().await;
                                            if let Some(CommandValue::Mapped(vk)) = el {
                                                kanata.release_vk(&vk);
                                                debug!(
                                                    "Releasing previously mapped key for command: {} -> {}",
                                                    command, vk
                                                );
                                            }
                                            kanata.press_vk(&new_key);
                                            debug!("Pressing key: {}", new_key);
                                            command_state.insert(command_key.clone(), res);
                                        }
                                    }
                                } else {
                                    let key = format!("{}.{}", app, command_key);
                                    if let Some(CommandValue::Mapped(vk)) = command_state.get(&key)
                                    {
                                        let mut kanata = kanata.lock().await;
                                        kanata.release_vk(&vk);
                                        debug!(
                                            "Releasing mapped key for command: {} -> {}",
                                            command, vk
                                        );
                                        command_state.remove(&key);
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        let res = write_error!(command_process.status().await);
                        let key = format!("{}.{}", app, command_key);
                        let res = res.success();
                        match command_state.get(&key) {
                            Some(CommandValue::Single(_, state)) if *state == res => {}
                            el => {
                                let mut kanata = kanata.lock().await;
                                if let Some(CommandValue::Mapped(vk)) = el {
                                    kanata.release_vk(&vk);
                                }
                                if res {
                                    debug!("Pressing key: {}", key);
                                    kanata.press_vk(&key);
                                } else {
                                    debug!("Releasing key: {}", key);
                                    kanata.release_vk(&key);
                                }
                                command_state.insert(key.clone(), CommandValue::Single(key, res));
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10_000)).await;
        }
    }
}

async fn vk_agent(
    bundle_ids: Vec<String>,
    input_source_ids: Vec<String>,
    kanata: Arc<Mutex<Kanata>>,
    mut app_rx: Receiver<String>,
    mut input_source_rx: Receiver<String>,
) {
    let mut current_app_vk = vk(&bundle_ids, frontmost_app_bundle_id().unwrap());
    debug!("App: {current_app_vk:?}");

    let mut current_input_source_vk = vk(&input_source_ids, input_source());
    debug!("Input Source: {current_input_source_vk:?}");
    {
        let mut kanata = kanata.lock().await;
        kanata.init_vks(&input_source_ids, &current_input_source_vk);

        kanata.init_vks(&bundle_ids, &current_app_vk);
    }

    loop {
        tokio::select! {
            _ = app_rx.changed() => {
                let new_app_vk = vk(&bundle_ids, app_rx.borrow().clone());
                if current_app_vk == new_app_vk {
                    continue;
                }
                debug!("App: {current_app_vk:?} -> {new_app_vk:?}");
                if let Some(vk) = &current_app_vk {
                        let mut kanata = kanata.lock().await;
                    kanata.release_vk(vk)
                }
                if let Some(vk) = &new_app_vk {

                    let mut kanata = kanata.lock().await;
                    kanata.press_vk(vk)

                }
                current_app_vk = new_app_vk;
            }
            _ = input_source_rx.changed() => {
                let new_input_source_vk = vk(&input_source_ids, input_source_rx.borrow().clone());
                if current_input_source_vk == new_input_source_vk {
                    continue;
                }
                debug!("Input Source: {current_input_source_vk:?} -> {new_input_source_vk:?}");
                if let Some(vk) = &current_input_source_vk {
                    let mut kanata = kanata.lock().await;
                    kanata.release_vk(vk)
                }
                if let Some(vk) = &new_input_source_vk {
                    let mut kanata = kanata.lock().await;
                    kanata.press_vk(vk)
                }
                current_input_source_vk = new_input_source_vk;
            }
        }
    }
}
