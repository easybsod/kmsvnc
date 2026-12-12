use clap::Parser;

use crate::logging::LogLevel;

#[derive(Parser, Debug)]
#[command(
    name = "kmsvnc",
    about = "KMS-based VNC server with mouse & keyboard input"
)]
pub struct Config {
    /// DRM device path (e.g. /dev/dri/card0). Auto-detects if not specified.
    #[arg(short, long)]
    pub device: Option<String>,

    /// Try EGL/GLES GPU snapshots before CPU mmap capture (optional runtime libraries).
    #[arg(long)]
    pub gpu_readback: bool,

    /// VNC listen port
    #[arg(short, long, default_value_t = 5900)]
    pub port: u16,

    /// Maximum frames per second
    #[arg(short, long, default_value_t = 30)]
    pub fps: u32,

    /// VNC listen address
    #[arg(short, long, default_value = "127.0.0.1")]
    pub listen: String,

    /// ZRLE compression level (0-9); -1 disables ZRLE and uses RAW.
    #[arg(long, default_value_t = 3, allow_negative_numbers = true, value_parser = clap::value_parser!(i32).range(-1..=9))]
    pub compression_level: i32,

    /// Capture only; do not create or inject through uinput devices.
    #[arg(long)]
    pub no_input: bool,

    /// Minimum log severity (stdout); off disables application logs.
    #[arg(long, value_enum, default_value = "info")]
    pub log_level: LogLevel,

    /// VNC password for authentication (Type 2). No auth if omitted.
    #[arg(long)]
    pub password: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_defaults_to_loopback() {
        assert_eq!(Config::try_parse_from(["kmsvnc"]).unwrap().listen, "127.0.0.1");
        assert_eq!(
            Config::try_parse_from(["kmsvnc", "--listen", "0.0.0.0"]).unwrap().listen,
            "0.0.0.0"
        );
    }

    #[test]
    fn gpu_readback_is_opt_in() {
        assert!(!Config::try_parse_from(["kmsvnc"]).unwrap().gpu_readback);
        assert!(Config::try_parse_from(["kmsvnc", "--gpu-readback"]).unwrap().gpu_readback);
    }

    #[test]
    fn log_level_cli() {
        assert_eq!(Config::try_parse_from(["kmsvnc"]).unwrap().log_level, LogLevel::Info);
        for (name, level) in [
            ("off", LogLevel::Off), ("error", LogLevel::Error),
            ("warn", LogLevel::Warn), ("info", LogLevel::Info),
            ("debug", LogLevel::Debug), ("trace", LogLevel::Trace),
        ] {
            assert_eq!(
                Config::try_parse_from(["kmsvnc", "--log-level", name]).unwrap().log_level,
                level,
            );
        }
        assert!(Config::try_parse_from(["kmsvnc", "--log-level", "verbose"]).is_err());
    }

    #[test]
    fn compression_level_defaults_and_valid_values() {
        assert_eq!(Config::try_parse_from(["kmsvnc"]).unwrap().compression_level, 3);
        for level in -1..=9 {
            let value = level.to_string();
            let config = Config::try_parse_from(["kmsvnc", "--compression-level", &value]).unwrap();
            assert_eq!(config.compression_level, level);
        }
        assert_eq!(Config::try_parse_from(["kmsvnc", "--compression-level=-1"]).unwrap().compression_level, -1);
    }

    #[test]
    fn compression_level_rejects_invalid_values() {
        for value in ["-2", "10", "1.5", "abc"] {
            assert!(Config::try_parse_from(["kmsvnc", "--compression-level", value]).is_err());
        }
        assert!(Config::try_parse_from(["kmsvnc", "--no-zrle"]).is_err());
    }
}
