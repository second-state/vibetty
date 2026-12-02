use clap::Parser;

mod broker;
mod config;
mod herdr_runner;
mod mqtt;
mod protocol;
mod update;
mod ws;

mod terminal;

mod ui;

use config::{Cli, Commands};

mod setup;
mod skill;

/// 空操作 tracing subscriber:吞掉所有 tracing 事件。用于屏蔽 rumqttd 的 tracing 日志
/// (rumqttd 用 tracing,不是 log)。见 `logger_init`。
mod null_subscriber {
    use std::sync::atomic::{AtomicU64, Ordering};
    use tracing::{Event, Metadata, Subscriber, span};

    pub struct Null {
        next: AtomicU64,
    }

    impl Null {
        pub const fn new() -> Self {
            Self {
                next: AtomicU64::new(1),
            }
        }
    }

    impl Subscriber for Null {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            false
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

fn logger_init() -> anyhow::Result<flexi_logger::LoggerHandle> {
    use flexi_logger::{FileSpec, Logger, WriteMode};

    // rumqttd 用 tracing,装个空 subscriber 吞掉它的日志(走 set_global_default,不抢 log logger)。
    let _ = tracing::subscriber::set_global_default(null_subscriber::Null::new());

    // 日志统一收进 ~/.vibetty/logs/,不再散落在进程 CWD(herdr 插件 pane 会把 CWD 设成
    // 被分享 pane 的项目目录,以前每个项目都会被丢一个 log 文件)。文件名带上 cwd 的
    // 完整路径、斜杠换成横线(如 vibetty--Users-chensiheng-workspace-vibetty),跟
    // Claude 的 project 目录命名一个思路;拿不到 cwd 兜底 default。
    let log_dir = dirs::home_dir()
        .map(|h| h.join(".vibetty").join("logs"))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    std::fs::create_dir_all(&log_dir).ok();
    let cwd_tag = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().replace(['/', '\\'], "-"))
        .unwrap_or_else(|| "default".to_string());
    let file_spec = FileSpec::default()
        .suppress_timestamp()
        .directory(&log_dir)
        .basename(format!("vibetty-{cwd_tag}"));

    // 默认 info(RUST_LOG 优先)。rumqttc 用 log crate,强制 off 屏蔽。
    let spec = {
        let parsed = flexi_logger::LogSpecification::env_or_parse("info")?;
        let mut builder =
            flexi_logger::LogSpecBuilder::from_module_filters(parsed.module_filters());
        builder.module("rumqttc", flexi_logger::LevelFilter::Off);
        builder.finalize()
    };
    let logger = Logger::with(spec)
        .log_to_file(file_spec)
        .append() // 每次启动接着上次写;达到 rotate 的 10MB 才轮转成新文件
        .write_mode(WriteMode::BufferAndFlush)
        .rotate(
            flexi_logger::Criterion::Size(10_000_000), // 10MB
            flexi_logger::Naming::Numbers,
            flexi_logger::Cleanup::KeepForDays(5),
        )
        .format_for_files(flexi_logger::detailed_format)
        .start()?;

    Ok(logger)
}

#[tokio::main]
async fn main() {
    dotenv::dotenv().ok();

    // rustls 0.23:依赖树里 ring(reqwest 的 rustls-tls)和 aws-lc-rs(rumqttc 的
    // use-rustls)两个 crypto 后端同时启用,此时裸 `ClientConfig::builder()` 会 panic
    // ("no process-level CryptoProvider available")。rumqttc 的 mqtts:// 路径
    // (Transport::tls_with_default_config)正是裸 builder,进程早期装 ring 作 process
    // default 才能连;reqwest 自己显式选 provider,装不装都一样。重复装返回 Err,忽略。
    // 889da88(vibetty update)把 reqwest 拉回树里起,v0.4.3-rc.1 之后的版本都受影响。
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let _logger = logger_init().expect("Failed to initialize logger");

    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Setup) => {
            if let Err(e) = setup::run_setup(cli.config.clone()) {
                eprintln!("Setup error: {e}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Skill { action }) => {
            if let Err(e) = skill::run_skill(action) {
                eprintln!("Skill error: {e}");
                std::process::exit(1);
            }
            return;
        }

        Some(Commands::Herdr {
            target,
            auto_submit,
        }) => {
            return run_herdr_mode(cli.config.clone(), target, auto_submit).await;
        }
        Some(Commands::ShareHerdr { target, list }) => {
            let result = if list {
                herdr_runner::list_shared().await
            } else {
                herdr_runner::run_share_herdr(target).await
            };
            if let Err(e) = result {
                // {e:#}:anyhow 沿 source 链打印(SDK 包装错误如 "setup callback failed"
                // 的真实原因在链里),否则只看得到通用文案。
                eprintln!("Error: {e:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Update { tag }) => {
            if let Err(e) = update::run(tag).await {
                eprintln!("Update error: {e}");
                std::process::exit(1);
            }
            return;
        }
        Some(Commands::Broker) => {
            return run_broker_only(cli.config.as_deref()).await;
        }
        None => {}
    }

    // Default: Run mode
    let mut args = cli.run_args();

    // 不带 `-- <command>` 时默认跑 $SHELL(和 tmux/herdr 一个思路);
    // $SHELL 未设置时按平台兜底。原先直接报错退出。
    let command = if args.command.is_empty() {
        let fallback = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let shell = std::env::var("SHELL").unwrap_or_else(|_| fallback.to_string());
        log::info!("No command given, falling back to $SHELL: {shell}");
        vec![shell]
    } else {
        std::mem::take(&mut args.command)
    };

    log::info!("Starting Vibetty with command: {:?}", command);

    let (cli_tx, cli_rx) = tokio::sync::mpsc::channel(1024);
    let (tx, rx) = tokio::sync::broadcast::channel(1024);
    drop(rx);

    let (ui_tx, ui_rx) = tokio::sync::mpsc::channel(1024);

    // 可选 MQTT:有 [mqtt] 段就把整段配置交给 run_command。
    // boot 自动起(enable→client、builtin_broker→broker)+ footer 按钮起停都在 run_command 里;
    // enable / builtin_broker 现在纯粹当 auto-start 标志(不再用来藏按钮或必起 transport)。
    let mqtt_cfg = args.mqtt_config();

    // Init TUI
    let mut tui = ui::init_terminal().expect("Failed to initialize terminal");
    // 菜单弹窗快捷键:`[ui] menu_key`(如 "ctrl+o");未配置/解析失败用默认值。
    let menu_key = args
        .menu_key()
        .and_then(|s| match ui::parse_keybinding(&s) {
            Some(kb) => Some(kb),
            None => {
                log::warn!("[ui] invalid menu_key {s:?} in config, falling back to default");
                None
            }
        })
        .unwrap_or_else(|| {
            ui::parse_keybinding(ui::DEFAULT_MENU_KEY).expect("default menu key parses")
        });
    // 鼠标透传 gate:子进程请求鼠标模式时由 ws 循环置位,事件循环据此转发 SGR。
    let mouse_gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    ui::spawn_event_loop(ui_tx, menu_key, mouse_gate.clone());

    let mut ui_title = String::new();
    let mut ui_rx = ui_rx;

    let border = args.border().unwrap_or(true);
    if let Err(e) = ws::run_command(
        command,
        cli_rx,
        &mut ui_rx,
        tx.clone(),
        cli_tx,
        mqtt_cfg,
        &mut tui,
        &mut ui_title,
        args.auto_submit,
        args.scrollback_lines,
        border,
        mouse_gate,
        menu_key,
    )
    .await
    {
        log::error!("Error in command execution: {}", e);
    }

    ui::cleanup_terminal(&mut tui).ok();
}

/// `vibetty broker`:只启动内置 MQTT broker 然后驻留(Ctrl-C 退出)。
/// 端口已被占(已有实例在跑)→ log warn 后干净退出,不报错——目标状态已达成。
async fn run_broker_only(config: Option<&std::path::Path>) {
    let Some(cfg) = config::read_mqtt_config(config) else {
        eprintln!("Error: no [mqtt] section in the config — nothing to serve");
        std::process::exit(1);
    };
    let port = cfg.builtin_port();
    // 预检端口:bind 失败 = 已有 broker 在跑(别的 vibetty 实例或本命令的上次启动)。
    if std::net::TcpListener::bind(("0.0.0.0", port)).is_err() {
        log::warn!("[broker] port {port} already in use — broker appears to be running");
        println!("broker already running on port {port} — nothing to do");
        return;
    }
    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    if let Err(e) = broker::spawn_builtin(&cfg, alive) {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
    log::info!("[broker] rumqttd serving on 0.0.0.0:{port} (Ctrl-C to stop)");
    println!("broker listening on 0.0.0.0:{port} — Ctrl-C to stop");
    // broker 跑在独立 OS 线程上,进程退出它就死——所以这里驻留到 Ctrl-C。
    tokio::signal::ctrl_c().await.ok();
    log::info!("[broker] Ctrl-C, exiting");
}

/// `vibetty herdr <target>` 模式:attach 到 herdr agent 终端,经 MQTT 分享。
/// `run_herdr` 自包含(自己 init TUI + 事件循环 + channel);这里只读配置后转发。
async fn run_herdr_mode(
    config: Option<std::path::PathBuf>,
    target: Option<String>,
    auto_submit: bool,
) {
    // target:位置参数优先,否则读 VIBETTY_HERDR_TARGET env(herdr share action 开出的 pane 走 env)。
    let target = target
        .or_else(|| std::env::var(herdr_runner::HERDR_TARGET_ENV).ok())
        .filter(|s| !s.trim().is_empty());
    let Some(target) = target else {
        eprintln!(
            "Error: no target. Pass a target id or set {}.",
            herdr_runner::HERDR_TARGET_ENV
        );
        return;
    };
    log::info!("Starting Vibetty (herdr attach): target={target}");

    let mqtt_cfg = config::read_mqtt_config(config.as_deref());

    if let Err(e) = herdr_runner::run_herdr(target, mqtt_cfg, auto_submit).await {
        log::error!("Error in herdr attach execution: {}", e);
    }
}
