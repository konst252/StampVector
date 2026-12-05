#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
#[cfg(not(target_os = "windows"))]
use gpui::{prelude::*, App, Bounds, Focusable, WindowBounds, WindowOptions, px, size};
#[cfg(not(target_os = "windows"))]
use openvector_gui::OpenVectorApp;

#[cfg(target_os = "windows")]
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    let smoke = first.as_deref() == Some(std::ffi::OsStr::new("--smoke"));
    let input = if smoke { arguments.next() } else { first };
    if smoke && input.is_none() {
        eprintln!("Usage: openvector-gui --smoke IMAGE [OUTPUT.svg]");
        std::process::exit(2);
    }
    let output = if smoke {
        Some(arguments.next().map(PathBuf::from).unwrap_or_else(|| {
            std::env::temp_dir().join(format!("stampvector-smoke-{}.svg", std::process::id()))
        }))
    } else {
        None
    };
    if arguments.next().is_some() {
        eprintln!("Usage: StampVector [IMAGE] | --smoke IMAGE [OUTPUT.svg]");
        std::process::exit(2);
    }
    if let Some(output_path) = output {
        let input_path = PathBuf::from(input.expect("input path"));
        if let Err(error) = openvector_gui::win2d::run_smoke(&input_path, &output_path) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    std::process::exit(openvector_gui::win2d::run(input.map(PathBuf::from)));
}

#[cfg(not(target_os = "windows"))]
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    let smoke = first.as_deref() == Some(std::ffi::OsStr::new("--smoke"));
    let input = if smoke { arguments.next() } else { first };
    if smoke && input.is_none() {
        eprintln!("Usage: openvector-gui --smoke IMAGE [OUTPUT.svg]");
        std::process::exit(2);
    }
    let output = if smoke {
        Some(arguments.next().map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join(format!("openvector-smoke-{}.svg", std::process::id()))))
    } else { None };
    if arguments.next().is_some() {
        eprintln!("Usage: openvector-gui [IMAGE] | --smoke IMAGE [OUTPUT.svg]");
        std::process::exit(2);
    }
    gpui_platform::application().with_assets(openvector_gui::assets::Assets).run(move |cx: &mut App| {
        if let Err(error) = openvector_gui::assets::register_fonts(cx) {
            eprintln!("Cannot load bundled fonts: {error}"); std::process::exit(1);
        }
        #[cfg(target_os = "macos")]
        openvector_gui::app::install_app_menu(cx);
        let bounds = Bounds::centered(None, size(px(1180.0), px(760.0)), cx);
        let window = cx.open_window(WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(760.0), px(500.0))),
            // Wayland compositors match this to dev.micr.openvector.desktop for the window
            // and dock icon; Windows reads the exe's embedded icon instead (build.rs).
            app_id: Some("dev.micr.openvector".into()),
            ..Default::default()
        }, |window, cx| {
            window.set_window_title("StampVector");
            let app = cx.new(|cx| {
                let mut app = match OpenVectorApp::new(cx) {
                    Ok(app) => app,
                    Err(error) => { eprintln!("Cannot start OpenVector: {error}"); std::process::exit(1); },
                };
                if let Some(input) = input {
                    if let Some(output) = output { app.start_smoke(input.into(), output, cx); }
                    else { app.open(input.into(), cx); }
                }
                app
            });
            app.focus_handle(cx).focus(window, cx);
            app
        });
        if let Err(error) = window {
            eprintln!("Cannot open OpenVector window: {error}");
            std::process::exit(1);
        }
        cx.activate(true);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() { cx.quit(); }
        }).detach();
    });
}
