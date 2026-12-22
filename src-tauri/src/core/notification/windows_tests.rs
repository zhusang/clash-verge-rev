use super::{APP_HANDLE, Handle};
use std::{sync::mpsc, thread, time::Duration};
use tauri::{WebviewUrl, WebviewWindowBuilder};

// Use a real local WebView2 page. No DinoVPN setup, network, proxy or saved profiles.
const PAGE: &[u8] = br#"<!doctype html><script>
(async () => {
  const { invoke, transformCallback } = window.__TAURI_INTERNALS__;
  const received = { clash: 0, verge: 0, proxy: 0 };
  let complete;
  const delivered = new Promise(resolve => { complete = resolve; });
  try {
    await Promise.all(Object.keys(received).map(key => invoke('plugin:event|listen', {
      event: 'verge://refresh-' + key + '-config', target: { kind: 'Any' },
      handler: transformCallback(({ payload }) => {
        if (payload !== (key === 'proxy' ? null : 'yes')) return invoke('failed');
        received[key]++;
        if (Object.values(received).every(n => n === 100)) complete();
      })
    })));
    await invoke('start');
    for (let i = 0; i < 100; i++) await invoke('ping');
    await delivered;
    await invoke('done');
  } catch (_) { invoke('failed'); }
})();
</script>"#;

#[test]
#[ignore = "requires an interactive Windows session and WebView2; run separately with and without tauri-dev"]
fn background_refresh_during_webview_ipc() -> anyhow::Result<()> {
    let (finished, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = finished.send(run_webview());
    });
    let exit_code = result.recv_timeout(Duration::from_secs(30))??;
    assert_eq!(exit_code, 0, "WebView2 failed to receive the refresh events");
    Ok(())
}

fn run_webview() -> anyhow::Result<i32> {
    let data = tempfile::tempdir()?;
    let path = data.path().to_owned();
    let app = tauri::Builder::default()
        .any_thread()
        .setup(move |app| {
            APP_HANDLE
                .set(app.handle().clone())
                .map_err(|_| "run this test in isolation")?;
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .visible(false)
                .focused(false)
                .data_directory(path)
                .on_web_resource_request(|_, response| {
                    *response.body_mut() = std::borrow::Cow::Borrowed(PAGE);
                })
                .build()?;
            Ok(())
        })
        .invoke_handler(|invoke| {
            match invoke.message.command() {
                "start" => {
                    // Recreate a busy UI thread. The first refresh must be queued
                    // without waiting for this IPC handler to finish.
                    let (sent, queued) = mpsc::channel();
                    thread::spawn(move || {
                        Handle::refresh_clash();
                        let _ = sent.send(());
                        Handle::refresh_verge();
                        Handle::refresh_proxy();
                        for _ in 1..100 {
                            Handle::refresh_clash();
                            Handle::refresh_verge();
                            Handle::refresh_proxy();
                        }
                    });
                    if queued.recv_timeout(Duration::from_secs(3)).is_err() {
                        Handle::app_handle().exit(2);
                    }
                }
                "ping" => {}
                "done" => Handle::app_handle().exit(0),
                _ => Handle::app_handle().exit(1),
            }
            invoke.resolver.resolve(());
            true
        })
        .build(tauri::generate_context!())?;
    Ok(app.run_return(|_, _| {}))
}
