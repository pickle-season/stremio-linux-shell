mod app;
mod config;
mod constants;
mod instance;
mod ipc;
mod player;
mod server;
mod shared;
mod tray;
mod webview;

use app::{App, AppEvent};
use clap::Parser;
use config::Config;
use constants::{STARTUP_URL, URI_SCHEME};
use glutin::{display::GetGlDisplay, surface::GlSurface};
use instance::{Instance, InstanceEvent};
use ipc::{IpcEvent, IpcEventMpv};
use player::{Player, PlayerEvent};
use rust_i18n::i18n;
use server::Server;
use shared::{types::UserEvent, with_gl, with_renderer_read, with_renderer_write};
use std::{num::NonZeroU32, process::ExitCode, rc::Rc, time::Duration};
use futures::executor::LocalPool;
use futures::task::LocalSpawnExt;
use tray::Tray;
use webview::{WebView, WebViewEvent};
use winit::{
    event_loop::{ControlFlow, EventLoop},
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
};

i18n!("locales", fallback = "en");

#[derive(Parser, Debug)]
#[command(version, ignore_errors(true))]
struct Args {
    /// Open dev tools
    #[arg(short, long)]
    dev: bool,
    /// Startup url
    #[arg(short, long, default_value = STARTUP_URL)]
    url: String,
    /// Open a deeplink
    #[arg(short, long)]
    open: Option<String>,
    /// Disable server
    #[arg(short, long)]
    no_server: bool,
}

//use std::future;
use mpris_server::{zbus::Result as ZResult, Metadata, PlaybackStatus, Player as MprisPlayer, Time, TrackId};
use tracing::{debug};
use crate::player::MpvPropertyValue;
use crate::player::MpvPropertyValue::Float;

enum MprisCommand {
    SetPosition(Time),
    SetPlaybackStatus(PlaybackStatus),
    SetRate(f64),
    Seeked(Time),
    SetMetadata(Metadata),
    // PlayPause,
    // SetMetadata(Metadata),
    // whatever else you need
}

async fn build_mpris() -> MprisPlayer {
    debug!("Building MPRIS player");
    let player = MprisPlayer::builder("com.stremio.Stremio")
        .can_play(true)
        .can_pause(true)
        .can_seek(true)
        .can_control(true)
        .can_go_next(true)
        .can_go_previous(true)
        .identity("Stremio")
        .desktop_entry("com.stremio.Stremio")
        .build()
        .await;
    debug!("{:?}", player);
    player.unwrap()
}

// TODO MPRIS: Take screenshot using commands/properties to use as artwork
// TODO MPRIS:

fn main() -> ExitCode {
    tracing_subscriber::fmt::init();

    let args = Args::parse();
    let config = Config::new();

    let mut webview = WebView::new(config.webview);
    if webview.should_exit() {
        return ExitCode::SUCCESS;
    }

    let instance = Instance::new(config.instance);
    if instance.running() {
        if let Some(deeplink) = args.open {
            instance.send(deeplink);
        }

        return ExitCode::SUCCESS;
    }

    instance.start();

    let mut server = Server::new(config.server);
    if !args.no_server {
        server.start(args.dev).expect("Failed to start server");
    }

    let tray = Tray::new(config.tray);
    let mut app = App::new();
    let mut player = Player::new();
    let mut metadata = Metadata::new();
    //metadata.set_trackid(Some(TrackId::try_from("/placeholder").unwrap()));
        //metadata.set_album(Some("placeholder".to_string()));
    //metadata.set_artist(Some(vec!["placeholder".to_string()]));

    player.observe_property("media-title".to_string());

    use futures::{channel::mpsc, select, FutureExt, StreamExt};

    let (mut tx, mut rx) = mpsc::unbounded::<MprisCommand>();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<(String, Vec<String>)>();

    use std::{rc::Rc, cell::RefCell};

    std::thread::spawn(move || {
        let mut pool = futures::executor::LocalPool::new();
        let mpris_player = Rc::new(futures::executor::block_on(build_mpris()));
        let mpris_player2 = Rc::clone(&mpris_player);
        let spawner = pool.spawner();

        spawner.spawn_local(async move {
            mpris_player.run().await;
        }).unwrap();

        let cmd_tx_play_pause = cmd_tx.clone();
        mpris_player2.connect_play_pause(move |_| {
            cmd_tx_play_pause.send(("cycle".to_string(), vec!["pause".to_string()])).ok();
        });
        let cmd_tx_play = cmd_tx.clone();
        mpris_player2.connect_play(move |_| {
            cmd_tx_play.send(("set".to_string(), vec!["pause".to_string(), "no".to_string()])).ok();
        });
        let cmd_tx_pause = cmd_tx.clone();
        mpris_player2.connect_pause(move |_| {
            cmd_tx_pause.send(("set".to_string(), vec!["pause".to_string(), "yes".to_string()])).ok();
        });

        let cmd_tx_seek = cmd_tx.clone();
        mpris_player2.connect_seek(move |_, time| {
            cmd_tx_seek.send(("seek".to_string(), vec![time.as_secs().to_string()])).ok();
        });
        spawner.spawn_local(async move {
            while let Some(cmd) = rx.next().await {
                match cmd {
                    MprisCommand::Seeked(t) => {
                        //debug!("Setting position to {:?}", t);
                        mpris_player2.seeked(t).await.ok();
                    }
                    MprisCommand::SetPosition(t) => {
                        //debug!("Setting position to {:?}", t);
                        mpris_player2.set_position(t);
                    }
                    MprisCommand::SetPlaybackStatus(status) => {
                        debug!("Setting playback status to {:?}", status);
                        mpris_player2.set_playback_status(status).await.ok();
                    }
                    MprisCommand::SetRate(rate) => {
                        debug!("Setting rate to {:?}", rate);
                        mpris_player2.set_rate(rate).await.ok();
                    }
                    MprisCommand::SetMetadata(m) => {
                        debug!("Setting metadata to {:?}", m);
                        mpris_player2.set_metadata(m).await.ok();
                    }
                }
            }
        }).unwrap();

        pool.run();
    });

    let mut event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");

    event_loop.set_control_flow(ControlFlow::Wait);

    let event_loop_proxy = event_loop.create_proxy();
    shared::EVENT_LOOP_PROXY.set(event_loop_proxy.clone()).ok();

    let mut needs_redraw = false;

    loop {
        if let Ok(cmd) = cmd_rx.try_recv() {
            player.command(cmd.0, cmd.1);
        }

        let timeout = match needs_redraw {
            true => Some(Duration::ZERO),
            false => None,
        };

        let status = event_loop.pump_app_events(timeout, &mut app);

        if let PumpStatus::Exit(exit_code) = status {
            server.stop().expect("Failed to stop server");
            webview.stop();
            instance.stop();
            shared::drop_renderer();
            shared::drop_gl();

            break ExitCode::from(exit_code as u8);
        }

        if needs_redraw {
            with_gl(|surface, context| {
                with_renderer_read(|renderer| {
                    player.render(renderer.fbo, renderer.width, renderer.height);
                    renderer.draw();
                });

                surface
                    .swap_buffers(context)
                    .expect("Failed to swap buffers");

                player.report_swap();
            });

            needs_redraw = false;
        }

        instance.events(|event| match event {
            InstanceEvent::Open(deeplink) => {
                event_loop_proxy.send_event(UserEvent::Raise).ok();

                if deeplink.starts_with(URI_SCHEME) {
                    let message = ipc::create_response(IpcEvent::OpenMedia(deeplink.to_string()));
                    webview.post_message(message);
                }
            }
        });

        tray.events(|event| {
            event_loop_proxy.send_event(event).ok();
        });

        app.events(|event| match event {
            AppEvent::Init => {
                webview.start();
            }
            AppEvent::Ready => {
                shared::with_gl(|surface, _| {
                    player.setup(Rc::new(surface.display()));
                });
            }
            AppEvent::Resized(size) => {
                with_gl(|surface, context| {
                    surface.resize(
                        context,
                        NonZeroU32::new(size.0 as u32).unwrap(),
                        NonZeroU32::new(size.1 as u32).unwrap(),
                    );

                    with_renderer_write(|renderer| {
                        renderer.resize(size.0, size.1);
                    });

                    webview.update();
                    needs_redraw = true;
                });
            }
            AppEvent::Focused(state) => {
                webview.focused(state);
            }
            AppEvent::Visibility(visible) => {
                let message = ipc::create_response(IpcEvent::Visibility(visible));
                webview.post_message(message);

                tray.update(visible);
            }
            AppEvent::Minimized(minimized) => {
                let message = ipc::create_response(IpcEvent::Minimized(minimized));
                webview.post_message(message);
            }
            AppEvent::Fullscreen(fullscreen) => {
                let message = ipc::create_response(IpcEvent::Fullscreen(fullscreen));
                webview.post_message(message);
            }
            AppEvent::MouseMoved(state) => {
                webview.mouse_moved(state);
            }
            AppEvent::MouseWheel(state) => {
                webview.mouse_wheel(state);
            }
            AppEvent::MouseInput(state) => {
                webview.mouse_input(state);
            }
            AppEvent::TouchInput(touch) => {
                webview.touch_input(touch);
            }
            AppEvent::KeyboardInput((key_event, modifiers)) => {
                webview.keyboard_input(key_event, modifiers);
            }
            AppEvent::FileHover((path, state)) => {
                webview.file_hover(path, state);
            }
            AppEvent::FileDrop(state) => {
                webview.file_drop(state);
            }
            AppEvent::FileCancel => {
                webview.file_cancel();
            }
        });

        webview.events(|event| match event {
            WebViewEvent::Ready => {
                webview.navigate(&args.url);
                webview.dev_tools(args.dev);
            }
            WebViewEvent::Loaded => {
                if let Some(deeplink) = &args.open
                    && deeplink.starts_with(URI_SCHEME)
                {
                    let message = ipc::create_response(IpcEvent::OpenMedia(deeplink.to_string()));
                    webview.post_message(message);
                }
            }
            WebViewEvent::Paint => {
                needs_redraw = true;
            }
            WebViewEvent::Resized => {
                webview.update();
                needs_redraw = true;
            }
            WebViewEvent::Cursor(cursor) => {
                app.set_cursor(cursor);
            }
            WebViewEvent::Open(url) => {
                futures::executor::block_on(app.open_url(url));
            }
            WebViewEvent::Ipc(data) => ipc::parse_request(data, |event| match event {
                IpcEvent::Init(id) => {
                    let message = ipc::create_response(IpcEvent::Init(id));
                    webview.post_message(message);
                }
                IpcEvent::Fullscreen(state) => {
                    app.set_fullscreen(state);
                }
                IpcEvent::OpenExternal(url) => {
                    futures::executor::block_on(app.open_url(url));
                }
                IpcEvent::Quit => {
                    event_loop_proxy.send_event(UserEvent::Quit).ok();
                }
                IpcEvent::Mpv(event) => match event {
                    IpcEventMpv::Observe(name) => {
                        player.observe_property(name);
                    }
                    IpcEventMpv::Command((name, args)) => {
                        player.command(name, args);
                    }
                    IpcEventMpv::Set(property) => {
                        player.set_property(property);
                    }
                    _ => {}
                },
                _ => {}
            }),
        });

        player.events(|event| match event {
            PlayerEvent::Start => {
                futures::executor::block_on(app.disable_idling());
            }
            PlayerEvent::Stop(error) => {
                futures::executor::block_on(app.enable_idling());

                let message = ipc::create_response(IpcEvent::Mpv(IpcEventMpv::Ended(error)));
                webview.post_message(message);
            }
            PlayerEvent::Update => {
                needs_redraw = true;
            }
            PlayerEvent::PropertyChange(property) => {
                debug!("property: {} = {:?}", property.name(), property.value());
                match property.name() {
                    "pause" => {
                        match property.value() {
                            Ok(MpvPropertyValue::Bool(value)) => {
                                if value {
                                    tx.unbounded_send(MprisCommand::SetPlaybackStatus(PlaybackStatus::Paused));
                                } else {
                                    tx.unbounded_send(MprisCommand::SetPlaybackStatus(PlaybackStatus::Playing));
                                }
                            }
                            _ => {}
                        }
                    }
                    "time-pos" => {
                        match property.value() {
                            Ok(MpvPropertyValue::Float(value)) => {
                                tx.unbounded_send(MprisCommand::SetPosition(Time::from_secs(value as i64)));
                            }
                            _ => {debug!("shit!! {:?}", property.value()); return;}
                        }
                    }
                    "speed" => {
                        match property.value() {
                            Ok(MpvPropertyValue::Float(value)) => {
                                tx.unbounded_send(MprisCommand::SetRate(value));
                            }
                            _ => {debug!("shit!! {:?}", property.value()); return;}
                        }
                    }
                    "media-title" => {
                        match property.value() {
                            Ok(MpvPropertyValue::String(title)) => {
                                metadata.set_title(Some(title));
                                tx.unbounded_send(MprisCommand::SetMetadata(metadata.clone()));
                            }
                            _ => {debug!("shit!! {:?}", property.value()); return;}
                        }
                    }
                    "duration" => {
                        match property.value() {
                            Ok(MpvPropertyValue::Float(length)) => {
                                metadata.set_length(Some(Time::from_secs(length as i64)));
                                tx.unbounded_send(MprisCommand::SetMetadata(metadata.clone()));
                            }
                            _ => {debug!("shit!! {:?}", property.value()); return;}
                        }
                    }
                    "path" => {
                        match property.value() {
                            Ok(MpvPropertyValue::String(path)) => {
                                metadata.set_url(Some(path));
                                tx.unbounded_send(MprisCommand::SetMetadata(metadata.clone()));
                            }
                            _ => {debug!("shit!! {:?}", property.value()); return;}
                        }
                    }
                    _ => {}
                }

                let message = ipc::create_response(IpcEvent::Mpv(IpcEventMpv::Change(property)));
                webview.post_message(message);

            }
        });
    }
}
