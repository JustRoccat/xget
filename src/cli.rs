use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "xget",
    version,
    about = "Fast multi-connection download manager. Run `xget <COMMAND> --help` for full options of that command."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Add {
        url: String,
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
        #[arg(short, long, value_name = "N")]
        connections: Option<usize>,
        #[arg(long, value_name = "LIMIT")]
        speed_limit: Option<String>,
        #[arg(long, default_value_t = 5)]
        retries: u32,
        #[arg(long = "mirror", value_name = "URL")]
        mirrors: Vec<String>,
        #[arg(long, default_value_t = false)]
        no_auto_mirror: bool,
        #[arg(long, default_value_t = false)]
        http3: bool,
        #[arg(long, default_value_t = 0)]
        seed: u64,
        #[arg(long, value_name = "LIST")]
        files: Option<String>,
        #[arg(long, default_value_t = false)]
        delta: bool,
        #[arg(long = "referer", value_name = "URL")]
        referer: Option<String>,
        #[arg(long = "selector", value_name = "STR")]
        selector: Option<String>,
        #[arg(long = "cookies", value_name = "STR")]
        cookies: Option<String>,
        #[arg(long = "cookies-file", value_name = "PATH")]
        cookies_file: Option<PathBuf>,
        #[arg(
            long = "captcha",
            value_name = "BROWSER",
            help = "solve captcha in browser, then take over cookies (auto or: firefox, librewolf, zen, waterfox, tor, chrome, chromium, brave, edge, opera, vivaldi, helium, arc, yandex)"
        )]
        captcha: Option<String>,
        #[arg(short = 'x', long = "proxy", value_name = "URL")]
        proxy: Option<String>,
        #[arg(
            long,
            value_name = "SPEC",
            help = "post-download check, e.g. sha256:HEX"
        )]
        checksum: Option<String>,
        #[arg(long, value_name = "BYTES")]
        expected_size: Option<u64>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    List {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    Pause {
        id: u32,
    },
    Resume {
        id: u32,
        #[arg(short, long)]
        connections: Option<usize>,
        #[arg(long = "mirror", value_name = "URL")]
        mirrors: Vec<String>,
        #[arg(long, default_value_t = false)]
        http3: bool,
        #[arg(long, default_value_t = false)]
        no_auto_mirror: bool,
        #[arg(long)]
        seed: Option<u64>,
        #[arg(short = 'x', long = "proxy", value_name = "URL")]
        proxy: Option<String>,
    },
    Remove {
        id: u32,
        #[arg(long, default_value_t = false)]
        delete_files: bool,
    },
    Status {
        id: Option<u32>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    Queue {
        #[arg(value_name = "URL")]
        urls: Vec<String>,
        #[arg(short, long, value_name = "FILE")]
        file: Option<PathBuf>,
        #[arg(long, default_value_t = 3)]
        concurrent: usize,
        #[arg(short, long)]
        connections: Option<usize>,
        #[arg(short, long)]
        output_dir: Option<PathBuf>,
        #[arg(long)]
        speed_limit: Option<String>,
        #[arg(long = "mirror", value_name = "URL")]
        mirrors: Vec<String>,
        #[arg(long, default_value_t = false)]
        no_auto_mirror: bool,
        #[arg(long, default_value_t = false)]
        http3: bool,
        #[arg(long, default_value_t = 0)]
        seed: u64,
        #[arg(short = 'x', long = "proxy", value_name = "URL")]
        proxy: Option<String>,
        #[arg(
            long,
            value_name = "SPEC",
            help = "post-download check, e.g. sha256:HEX"
        )]
        checksum: Option<String>,
        #[arg(long, value_name = "BYTES")]
        expected_size: Option<u64>,
    },
    Config {
        #[arg(long, default_value_t = false)]
        show: bool,
        #[arg(long, value_name = "N")]
        connections: Option<usize>,
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        #[arg(long, value_name = "LIMIT")]
        speed_limit: Option<String>,
        #[arg(long, default_value_t = false)]
        tcp_tuning: bool,
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    Req {
        url: String,
        #[arg(short = 'X', long, value_name = "M")]
        method: Option<String>,
        #[arg(short = 'H', long = "header", value_name = "NAME: VALUE")]
        headers: Vec<String>,
        #[arg(short = 'd', long = "data", value_name = "DATA")]
        data: Vec<String>,
        #[arg(long, value_name = "JSON")]
        json: Option<String>,
        #[arg(short = 'o', long, value_name = "FILE")]
        output: Option<PathBuf>,
        #[arg(short = 'v', long, default_value_t = false)]
        verbose: bool,
        #[arg(short = 'I', long = "head", default_value_t = false)]
        head: bool,
        #[arg(short = 'L', long = "location", default_value_t = false)]
        follow: bool,
        #[arg(long = "max-redirs", default_value_t = 10)]
        max_redirs: usize,
        #[arg(short = 's', long = "silent", default_value_t = false)]
        silent: bool,
        #[arg(long = "max-time", value_name = "SECS")]
        max_time: Option<f64>,
        #[arg(short = 'u', long = "user", value_name = "USER:PASS")]
        basic_auth: Option<String>,
        #[arg(short = 'b', long = "cookie", value_name = "DATA|FILE")]
        cookie: Option<String>,
        #[arg(long = "cookies-file", value_name = "PATH")]
        cookies_file: Option<PathBuf>,
        #[arg(short = 'c', long = "cookie-jar", value_name = "FILE")]
        cookiejar: Option<PathBuf>,
        #[arg(short = 'x', long = "proxy", value_name = "URL")]
        proxy: Option<String>,
        #[arg(short = 'k', long = "insecure", default_value_t = false)]
        insecure: bool,
        #[arg(long = "cert", value_name = "FILE")]
        cert: Option<PathBuf>,
        #[arg(long = "key", value_name = "FILE")]
        key: Option<PathBuf>,
        #[arg(short = 'A', long = "user-agent", value_name = "STR")]
        user_agent: Option<String>,
        #[arg(short = 'e', long = "referer", value_name = "URL")]
        referer: Option<String>,
    },
    Guide {
        #[arg(value_name = "PAGE")]
        page: Option<String>,
    },
    Serve {
        #[arg(value_name = "DIR")]
        dir: PathBuf,
        #[arg(short, long, default_value_t = 8080)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
    },
    Hook {
        #[arg(value_name = "BROWSER")]
        browser: String,
    },
    Verify {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        #[arg(long, value_name = "HASH")]
        sha256: Option<String>,
        #[arg(long, value_name = "HASH")]
        blake3: Option<String>,
    },
    Split {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        #[arg(short = 'n', long, value_name = "N")]
        parts: Option<usize>,
        #[arg(long, value_name = "BYTES")]
        size: Option<String>,
        #[arg(short, long, value_name = "DIR")]
        output_dir: Option<PathBuf>,
    },
    Join {
        #[arg(value_name = "SOURCE")]
        source: PathBuf,
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    Mirror {
        #[arg(value_name = "URL")]
        url: String,
        #[arg(short, long, default_value_t = false)]
        recursive: bool,
        #[arg(long, default_value_t = 5)]
        level: usize,
        #[arg(long = "include", value_name = "PATTERN")]
        include: Vec<String>,
        #[arg(long = "exclude", value_name = "PATTERN")]
        exclude: Vec<String>,
        #[arg(short, long, value_name = "DIR")]
        output_dir: Option<PathBuf>,
        #[arg(short, long, value_name = "N")]
        connections: Option<usize>,
        #[arg(long, value_name = "LIMIT")]
        speed_limit: Option<String>,
        #[arg(long, default_value_t = 5)]
        retries: u32,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        #[arg(long, value_name = "REGEX")]
        reject_regex: Option<String>,
    },
    Hls {
        #[arg(value_name = "PLAYLIST-URL")]
        playlist: String,
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
        #[arg(short, long, value_name = "N")]
        connections: Option<usize>,
        #[arg(long, value_name = "LIMIT")]
        speed_limit: Option<String>,
        #[arg(long, default_value_t = 5)]
        retries: u32,
        #[arg(short = 'x', long = "proxy", value_name = "URL")]
        proxy: Option<String>,
    },
    Mktorrent {
        #[arg(value_name = "PATH")]
        path: PathBuf,
        #[arg(long, value_name = "LIST")]
        trackers: Option<String>,
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        #[arg(long, value_name = "SIZE")]
        piece: Option<String>,
    },
    Daemon {
        #[arg(value_name = "ACTION")]
        action: String,
    },
    Completions {
        #[arg(value_name = "SHELL", help = "bash/zsh/fish/powershell/elvish")]
        shell: String,
    },
    Clear {},
    Retry {
        id: u32,
    },
    #[command(hide = true, name = "__daemon-run")]
    __DaemonRun {},
}
