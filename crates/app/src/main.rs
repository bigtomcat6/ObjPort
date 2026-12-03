// SPDX-License-Identifier: Apache-2.0
//! ObjPort macOS application entry point.

fn main() {
    #[cfg(all(feature = "demo", debug_assertions))]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let requested = objport_app::demo::DemoRequest::is_enabled()
            || args.iter().any(|arg| arg.starts_with("--demo"));
        if requested {
            // Never fall through to the production launch when a demo was
            // requested: that path reads the real profile and Keychain.
            match objport_app::demo::DemoRequest::from_args(args.iter()) {
                Ok(Some(request)) => match objport_app::demo::DemoBootstrap::new(request) {
                    Ok(bootstrap) => objport_app::ui::demo_support::launch(bootstrap),
                    Err(error) => eprintln!("ObjPort demo could not start: {error}"),
                },
                Ok(None) => objport_app::ui::launch_demo(),
                Err(error) => eprintln!("ObjPort demo arguments are invalid: {error}"),
            }
            return;
        }
    }
    objport_app::ui::launch();
}
