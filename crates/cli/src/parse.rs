use std::collections::HashMap;
use std::time::Duration;

use time::OffsetDateTime;

/// A command-line value the user typed wrongly.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ParseError {
    #[error("an instance name has 1 to 63 characters")]
    NameLength,
    #[error("an instance name uses lowercase letters, digits, and inner hyphens")]
    NameShape,
    #[error("{0}")]
    NameReserved(String),
    #[error("invalid memory size {0:?}")]
    MemorySize(String),
    #[error("invalid memory unit in {0:?} (use MiB or GiB)")]
    MemoryUnit(String),
    #[error("invalid disk size {0:?}")]
    DiskSize(String),
    #[error("invalid disk unit in {0:?} (use GiB)")]
    DiskUnit(String),
    #[error("invalid value {value:?} for --{flag}")]
    FlagValue { flag: String, value: String },
    #[error("--{0} needs a value")]
    FlagNeedsArgument(String),
    #[error("unknown flag --{0}")]
    UnknownFlag(String),
}

pub(crate) fn validate_name(name: &str, reserved: &[String]) -> Result<(), ParseError> {
    if name.is_empty() || name.len() > 63 {
        return Err(ParseError::NameLength);
    }
    if !bento_types::valid_name(name) {
        return Err(ParseError::NameShape);
    }
    if bento_types::is_reserved(name, reserved) {
        return Err(ParseError::NameReserved(
            bento_types::reserved_name_message(name),
        ));
    }
    Ok(())
}

pub(crate) fn parse_memory_mib(value: &str) -> Result<u64, ParseError> {
    let size_error = || ParseError::MemorySize(value.to_owned());
    let (number, unit) = split_size(value).ok_or_else(size_error)?;
    match unit.as_str() {
        "" | "M" | "MB" | "MIB" => Ok(number),
        "G" | "GB" | "GIB" => number.checked_mul(1024).ok_or_else(size_error),
        _ => Err(ParseError::MemoryUnit(value.to_owned())),
    }
}

pub(crate) fn parse_disk_gib(value: &str) -> Result<u64, ParseError> {
    let (number, unit) = split_size(value).ok_or_else(|| ParseError::DiskSize(value.to_owned()))?;
    match unit.as_str() {
        "" | "G" | "GB" | "GIB" => Ok(number),
        _ => Err(ParseError::DiskUnit(value.to_owned())),
    }
}

/// A positive number and its upper-cased unit suffix.
fn split_size(value: &str) -> Option<(u64, String)> {
    let value = value.trim().to_ascii_uppercase();
    let split = value
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_ascii_digit())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let number = value[..split].parse::<u64>().ok().filter(|&n| n != 0)?;
    Some((number, value[split..].trim().to_owned()))
}

pub(crate) fn format_cooldown(duration: Duration) -> String {
    if duration < Duration::from_secs(60) {
        return "less than a minute".into();
    }
    let minutes = duration.as_secs().div_ceil(60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    match (hours, minutes) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes}m"),
    }
}

pub(crate) fn ago(now: OffsetDateTime, then: Option<OffsetDateTime>) -> String {
    let Some(then) = then else {
        return "never".into();
    };
    let seconds = (now - then).whole_seconds();
    if seconds < 60 {
        "just now".into()
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

#[derive(Default)]
pub(crate) struct Flags {
    pub(crate) positionals: Vec<String>,
    pub(crate) values: HashMap<String, String>,
    pub(crate) booleans: HashMap<String, bool>,
}

/// Splits a command's arguments into flags and the rest. Flags may stand
/// before, between, or after the other arguments; `--` ends them.
pub(crate) fn parse_flags(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<Flags, ParseError> {
    let mut parsed = Flags::default();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument == "--" {
            parsed.positionals.extend_from_slice(&args[index + 1..]);
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            parsed.positionals.push(argument.clone());
            index += 1;
            continue;
        }
        let raw = argument.trim_start_matches('-');
        let (name, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(n, v)| (n, Some(v)));
        if bool_flags.contains(&name) {
            let value = match inline {
                None | Some("true") => true,
                Some("false") => false,
                Some(value) => {
                    return Err(ParseError::FlagValue {
                        flag: name.into(),
                        value: value.into(),
                    });
                }
            };
            parsed.booleans.insert(name.into(), value);
        } else if value_flags.contains(&name) {
            let value = if let Some(value) = inline {
                value.to_owned()
            } else {
                index += 1;
                args.get(index)
                    .cloned()
                    .ok_or_else(|| ParseError::FlagNeedsArgument(name.into()))?
            };
            parsed.values.insert(name.into(), value);
        } else {
            return Err(ParseError::UnknownFlag(name.into()));
        }
        index += 1;
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_time() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_754_827_200).unwrap()
    }

    #[test]
    fn flags_may_stand_anywhere_until_a_double_dash() {
        let parse = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
            parse_flags(&args, &["cpu"], &["force"])
        };
        for line in [
            "web --cpu 4 --force",
            "--cpu=4 web --force",
            "--force --cpu 4 web",
        ] {
            let flags = parse(line).unwrap();
            assert_eq!(flags.positionals, ["web"], "{line}");
            assert_eq!(flags.values["cpu"], "4", "{line}");
            assert!(flags.booleans["force"], "{line}");
        }
        assert_eq!(
            parse("web -- --force -").unwrap().positionals,
            ["web", "--force", "-"]
        );
        for (line, message) in [
            ("web --color", "unknown flag --color"),
            ("web --cpu", "--cpu needs a value"),
            ("web --force=maybe", "invalid value \"maybe\" for --force"),
        ] {
            assert_eq!(parse(line).err().unwrap().to_string(), message);
        }
    }

    #[test]
    fn parse_memory_mib_values() {
        for (input, expected) in [
            ("2048", Some(2048)),
            ("512M", Some(512)),
            ("512MiB", Some(512)),
            ("2G", Some(2048)),
            ("2GiB", Some(2048)),
            ("2gb", Some(2048)),
            (" 4 GiB ", Some(4096)),
            ("0", None),
            ("-1", None),
            ("2T", None),
            ("abc", None),
            ("", None),
        ] {
            assert_eq!(parse_memory_mib(input).ok(), expected, "{input:?}");
        }
    }

    #[test]
    fn parse_disk_gib_values() {
        for (input, expected) in [
            ("20", Some(20)),
            ("20G", Some(20)),
            ("20GiB", Some(20)),
            ("20gb", Some(20)),
            ("512M", None),
            ("0", None),
            ("x", None),
        ] {
            assert_eq!(parse_disk_gib(input).ok(), expected, "{input:?}");
        }
    }

    #[test]
    fn validate_instance_names() {
        let reserved = vec!["www".to_string(), "bento".to_string()];
        for name in ["web", "my-app-2", "a", "0z"] {
            assert!(validate_name(name, &reserved).is_ok(), "{name}");
        }
        for name in ["", "-web", "web-", "Web", "we_b", "we.b"] {
            assert!(validate_name(name, &reserved).is_err(), "{name}");
        }
        // A reserved name has a valid shape, so it is refused for the other
        // reason and the message says so (SPEC 10.4).
        for name in ["bento", "www"] {
            assert!(bento_types::valid_name(name), "{name} has a valid shape");
            let error = validate_name(name, &reserved).unwrap_err().to_string();
            assert!(error.contains("reserved"), "{name}: {error}");
        }
        // Nothing is reserved when the operator list is empty.
        assert!(validate_name("bento", &[]).is_ok());
    }

    #[test]
    fn cooldown_formatting() {
        for (duration, expected) in [
            (Duration::from_secs(30), "less than a minute"),
            (Duration::from_secs(90), "2m"),
            (Duration::from_secs(45 * 60), "45m"),
            (Duration::from_secs(60 * 60), "1h"),
            (Duration::from_secs(23 * 3600 + 59 * 60 + 5), "24h"),
            (Duration::from_secs(23 * 3600 + 30 * 60), "23h30m"),
            (Duration::from_secs(24 * 3600), "24h"),
        ] {
            assert_eq!(format_cooldown(duration), expected);
        }
    }

    #[test]
    fn ago_formatting() {
        let now = test_time();
        for (then, expected) in [
            (None, "never"),
            (Some(now - time::Duration::seconds(10)), "just now"),
            (Some(now - time::Duration::minutes(5)), "5m ago"),
            (Some(now - time::Duration::hours(3)), "3h ago"),
            (Some(now - time::Duration::hours(49)), "2d ago"),
        ] {
            assert_eq!(ago(now, then), expected);
        }
    }
}
