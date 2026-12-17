use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;
use wawatch::api::{self, SharedHub};
use wawatch::chrome::ExtensionLink;
use wawatch::hub::{ChatRef, Hub, HubOptions, Incoming, LinkStatus};

#[derive(Parser)]
#[command(name = "wawatch", about = "Let AI agents watch and answer your WhatsApp chats")]
struct Cli {
    /// Port for the local HTTP API (bound to 127.0.0.1)
    #[arg(long, env = "WAWATCH_PORT", default_value_t = 4747)]
    port: u16,
    /// Folder for settings.json and messages.jsonl [default: ~/.wawatch]
    #[arg(long, env = "WAWATCH_DATA")]
    data: Option<PathBuf>,
    /// Prefix added to every agent message. A blank value uses the default.
    #[arg(long, env = "WAWATCH_SIGNATURE", default_value = "🤖 ")]
    signature: String,
    /// Newest messages kept on disk and in memory
    #[arg(long, env = "WAWATCH_MAX_MESSAGES", default_value_t = 5000, value_parser = clap::value_parser!(u64).range(1..))]
    max_messages: u64,
    /// chrome: the WhatsApp Web tab from the extension. baileys: not ported yet, so the status stays 'starting'.
    #[arg(long, default_value = "baileys", value_parser = ["baileys", "chrome"])]
    transport: String,
    /// Fake chats, no WhatsApp connection
    #[arg(long)]
    demo: bool,
}

const DEMO_CHATS: [(&str, &str); 4] = [
    ("111@s.whatsapp.net", "Alice"),
    ("222@s.whatsapp.net", "Bob"),
    ("333@g.us", "Family trip"),
    ("444@g.us", "Book club"),
];
const DEMO_LINES: [&str; 4] = ["Where do we meet tomorrow?", "What time is the train?", "Can you send the hotel address?", "Thanks!"];

fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".wawatch")
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Fake incoming messages every 15 s, as the TypeScript --demo mode does.
async fn demo_feed(hub: SharedHub) {
    let period = Duration::from_secs(15);
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    for n in 0usize.. {
        tick.tick().await;
        let (chat_id, name) = DEMO_CHATS[n % DEMO_CHATS.len()];
        let sender = if chat_id.ends_with("@g.us") { "Dana" } else { name };
        let msg = Incoming {
            id: format!("demo-{n}"),
            chat_id: chat_id.to_string(),
            sender: sender.to_string(),
            from_me: false,
            text: DEMO_LINES[n % DEMO_LINES.len()].to_string(),
            timestamp: now_ms(),
            history: None,
        };
        if let Err(e) = hub.lock().unwrap().message(msg) {
            eprintln!("wawatch: demo message not saved: {e}");
        }
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.data.clone().unwrap_or_else(default_data_dir);
    let mut hub = Hub::new(HubOptions {
        data_dir: (!cli.demo).then(|| data_dir.clone()),
        signature: cli.signature.clone(),
        max_messages: cli.max_messages as usize,
    })?;

    if cli.demo {
        hub.link_status = LinkStatus::Open;
        let chats: Vec<ChatRef> = DEMO_CHATS.iter().map(|(id, name)| ChatRef { id: id.to_string(), name: name.to_string() }).collect();
        hub.chats(&chats);
    } else if cli.transport == "chrome" {
        hub.set_link(Arc::new(ExtensionLink::start(&data_dir)?));
    } else {
        eprintln!("wawatch: the {} transport is not ported yet. Serving saved data only.", cli.transport);
    }

    let hub: SharedHub = Arc::new(Mutex::new(hub));
    if cli.demo {
        tokio::spawn(demo_feed(hub.clone()));
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", cli.port)).await?;
    println!("wawatch API: http://127.0.0.1:{}/api/state", cli.port);
    axum::serve(listener, api::router(hub)).await
}
