use std::time::Duration;

pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Default)]
pub(crate) struct ResourceOptions {
    pub device_ids: Vec<String>,
    pub device_num: i64,
    pub device_num_set: bool,
    pub cpu: i64,
    pub cpu_set: bool,
    pub memory: i64,
    pub memory_set: bool,
}

#[derive(Clone)]
pub(crate) struct SubmitOptions {
    pub resource: ResourceOptions,
    pub priority: i64,
    pub timeout: Option<Duration>,
    pub timeout_set: bool,
    pub wait: bool,
    pub command: String,
    pub command_set: bool,
    pub command_argv: Vec<String>,
    pub script_path: String,
    pub image: String,
    pub workdir: String,
    pub container_user: String,
    pub environment: std::collections::BTreeMap<String, String>,
    pub mounts: Vec<String>,
    pub project: bool,
    pub output: String,
}

#[derive(Clone)]
pub(crate) struct TasksOptions {
    pub all: bool,
    pub history: bool,
    pub sandboxes: bool,
    pub health: bool,
    pub no_command: bool,
    pub since: Duration,
    pub topk: i64,
    pub ids: Vec<String>,
    pub status: String,
    pub user: String,
    pub command: Option<regex::Regex>,
    pub color: Option<bool>,
}

impl Default for TasksOptions {
    fn default() -> Self {
        Self {
            all: false,
            history: false,
            sandboxes: false,
            health: false,
            no_command: false,
            since: Duration::from_secs(2 * 3600),
            topk: -1,
            ids: Vec::new(),
            status: String::new(),
            user: String::new(),
            command: None,
            color: None,
        }
    }
}

pub(crate) fn option_value(args: &[String], index: &mut usize) -> Result<String, String> {
    let argument = &args[*index];
    if *index + 1 >= args.len() {
        return Err(format!("{} 缺少参数", argument));
    }
    *index += 1;
    Ok(args[*index].clone())
}

pub(crate) fn consume_resource_option(
    args: &[String],
    index: &mut usize,
    options: &mut ResourceOptions,
) -> Result<bool, String> {
    let argument = args[*index].clone();
    match argument.as_str() {
        "--device" => {
            let raw = option_value(args, index)?;
            let device_id = raw.trim().to_string();
            if device_id.is_empty() {
                return Err("--device 不能为空".to_string());
            }
            options.device_ids.push(device_id);
        }
        "--devices" => {
            let raw = option_value(args, index)?;
            let count = options.device_ids.len();
            for item in raw.split(',') {
                let item = item.trim();
                if !item.is_empty() {
                    options.device_ids.push(item.to_string());
                }
            }
            if options.device_ids.len() == count {
                return Err("--devices 不能为空".to_string());
            }
        }
        "--device-num" => {
            let raw = option_value(args, index)?;
            options.device_num = non_negative_integer("--device-num", &raw)?;
            options.device_num_set = true;
        }
        "--cpu" => {
            let raw = option_value(args, index)?;
            options.cpu = non_negative_integer("--cpu", &raw)?;
            options.cpu_set = true;
        }
        "--mem" => {
            let raw = option_value(args, index)?;
            options.memory = non_negative_integer("--mem", &raw)?;
            options.memory_set = true;
        }
        _ => return Ok(false),
    }
    if !options.device_ids.is_empty() {
        options.device_num = 0;
    }
    Ok(true)
}

#[allow(dead_code)]
pub(crate) fn apply_positional_resources(
    options: &mut ResourceOptions,
    positionals: &[String],
) -> Result<(), String> {
    if !positionals.is_empty() && !options.device_num_set && options.device_ids.is_empty() {
        options.device_num = non_negative_integer("device_num", &positionals[0])?;
        options.device_num_set = true;
    }
    if positionals.len() > 1 && !options.cpu_set {
        options.cpu = non_negative_integer("cpu", &positionals[1])?;
    }
    if positionals.len() > 2 && !options.memory_set {
        options.memory = non_negative_integer("mem", &positionals[2])?;
    }
    if !options.device_ids.is_empty() {
        options.device_num = 0;
    }
    Ok(())
}

pub(crate) fn validate_resource_options(options: &mut ResourceOptions) -> Result<(), String> {
    if options.device_num_set && !options.device_ids.is_empty() {
        return Err("--device/--devices 与 --device-num 互斥".to_string());
    }
    if !options.device_num_set && options.device_ids.is_empty() {
        options.device_num = 1;
    }
    Ok(())
}

pub(crate) fn non_negative_integer(name: &str, raw: &str) -> Result<i64, String> {
    match raw.parse::<i64>() {
        Ok(value) if value >= 0 => Ok(value),
        _ => Err(format!(
            "{} 必须是非负整数: {}",
            name,
            super::output::go_quote(raw)
        )),
    }
}

pub(crate) fn positive_integer(name: &str, raw: &str) -> Result<i64, String> {
    match raw.parse::<i64>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(format!(
            "{} 必须是正整数: {}",
            name,
            super::output::go_quote(raw)
        )),
    }
}

pub(crate) fn parse_go_duration(input: &str) -> Result<i64, String> {
    let original = input;
    if input.is_empty() {
        return Err(format!(
            "time: invalid duration {}",
            super::output::go_quote(input)
        ));
    }
    let mut remaining = input;
    let negative = if let Some(rest) = remaining.strip_prefix('-') {
        remaining = rest;
        true
    } else if let Some(rest) = remaining.strip_prefix('+') {
        remaining = rest;
        false
    } else {
        false
    };
    if remaining == "0" {
        return Ok(0);
    }
    if remaining.is_empty() {
        return Err(format!(
            "time: invalid duration {}",
            super::output::go_quote(original)
        ));
    }
    let mut total: i128 = 0;
    while !remaining.is_empty() {
        let bytes = remaining.as_bytes();
        let mut index = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let integer_part = &remaining[..index];
        let mut fraction_part = "";
        let mut has_dot = false;
        if index < bytes.len() && bytes[index] == b'.' {
            has_dot = true;
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            fraction_part = &remaining[start..index];
        }
        if integer_part.is_empty() && fraction_part.is_empty() && !has_dot {
            return Err(format!(
                "time: invalid duration {}",
                super::output::go_quote(original)
            ));
        }
        if integer_part.is_empty() && fraction_part.is_empty() {
            return Err(format!(
                "time: invalid duration {}",
                super::output::go_quote(original)
            ));
        }
        remaining = &remaining[index..];
        let (unit_factor, unit_len): (i128, usize) = if remaining.starts_with("ns") {
            (1, 2)
        } else if remaining.starts_with("us") {
            (1_000, 2)
        } else if remaining.starts_with("µs") || remaining.starts_with("μs") {
            (1_000, 3)
        } else if remaining.starts_with("ms") {
            (1_000_000, 2)
        } else if remaining.starts_with('s') {
            (1_000_000_000, 1)
        } else if remaining.starts_with('m') {
            (60_000_000_000, 1)
        } else if remaining.starts_with('h') {
            (3_600_000_000_000, 1)
        } else {
            return Err(format!(
                "time: unknown unit in duration {}",
                super::output::go_quote(original)
            ));
        };
        remaining = &remaining[unit_len..];
        let integer_value: i128 = if integer_part.is_empty() {
            0
        } else {
            integer_part.parse::<i128>().map_err(|_| {
                format!(
                    "time: invalid duration {}",
                    super::output::go_quote(original)
                )
            })?
        };
        let fraction_len = fraction_part.len();
        if fraction_len > 18 {
            return Err(format!(
                "time: invalid duration {}",
                super::output::go_quote(original)
            ));
        }
        let fraction_value: i128 = if fraction_part.is_empty() {
            0
        } else {
            fraction_part.parse::<i128>().map_err(|_| {
                format!(
                    "time: invalid duration {}",
                    super::output::go_quote(original)
                )
            })?
        };
        let denominator = 10_i128.pow(fraction_len as u32);
        let combined = integer_value
            .checked_mul(denominator)
            .and_then(|value| value.checked_add(fraction_value))
            .ok_or_else(|| {
                format!(
                    "time: invalid duration {}",
                    super::output::go_quote(original)
                )
            })?;
        let contribution = combined
            .checked_mul(unit_factor)
            .and_then(|value| value.checked_div(denominator))
            .ok_or_else(|| {
                format!(
                    "time: invalid duration {}",
                    super::output::go_quote(original)
                )
            })?;
        total = total.checked_add(contribution).ok_or_else(|| {
            format!(
                "time: invalid duration {}",
                super::output::go_quote(original)
            )
        })?;
        let limit: i128 = if negative {
            1_i128 << 63
        } else {
            i64::MAX as i128
        };
        if total > limit {
            return Err(format!(
                "time: invalid duration {}",
                super::output::go_quote(original)
            ));
        }
    }
    let signed = if negative { -total } else { total };
    Ok(signed as i64)
}

pub(crate) fn go_duration_string(nanoseconds: i64) -> String {
    if nanoseconds == 0 {
        return "0s".to_string();
    }
    let negative = nanoseconds < 0;
    let mut value = nanoseconds as u64;
    if negative {
        value = value.wrapping_neg();
    }
    let mut buffer = [0u8; 48];
    let mut writer = buffer.len();
    if value < 1_000_000_000 {
        writer -= 1;
        buffer[writer] = b's';
        writer -= 1;
        let precision;
        if value == 0 {
            return "0s".to_string();
        } else if value < 1_000 {
            precision = 0;
            buffer[writer] = b'n';
        } else if value < 1_000_000 {
            precision = 3;
            writer -= 1;
            buffer[writer] = 0xC2;
            buffer[writer + 1] = 0xB5;
        } else {
            precision = 6;
            buffer[writer] = b'm';
        }
        value = format_fraction(&mut buffer, &mut writer, value, precision);
        writer = format_integer(&mut buffer, writer, value);
    } else {
        writer -= 1;
        buffer[writer] = b's';
        value = format_fraction(&mut buffer, &mut writer, value, 9);
        writer = format_integer(&mut buffer, writer, value % 60);
        value /= 60;
        if value > 0 {
            writer -= 1;
            buffer[writer] = b'm';
            writer = format_integer(&mut buffer, writer, value % 60);
            value /= 60;
        }
        if value > 0 {
            writer -= 1;
            buffer[writer] = b'h';
            writer = format_integer(&mut buffer, writer, value);
        }
    }
    if negative {
        writer -= 1;
        buffer[writer] = b'-';
    }
    String::from_utf8_lossy(&buffer[writer..]).to_string()
}

fn format_fraction(buffer: &mut [u8], writer: &mut usize, mut value: u64, precision: usize) -> u64 {
    let mut print = false;
    for _ in 0..precision {
        let digit = value % 10;
        print = print || digit != 0;
        if print {
            *writer -= 1;
            buffer[*writer] = b'0' + digit as u8;
        }
        value /= 10;
    }
    if print {
        *writer -= 1;
        buffer[*writer] = b'.';
    }
    value
}

fn format_integer(buffer: &mut [u8], mut writer: usize, mut value: u64) -> usize {
    if value == 0 {
        writer -= 1;
        buffer[writer] = b'0';
        return writer;
    }
    while value > 0 {
        writer -= 1;
        buffer[writer] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    writer
}

pub(crate) fn format_timeout_seconds(seconds: f64) -> String {
    go_duration_string((seconds * 1_000_000_000.0) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_durations() {
        assert_eq!(parse_go_duration("30m").unwrap(), 1_800_000_000_000);
        assert_eq!(parse_go_duration("90s").unwrap(), 90_000_000_000);
        assert_eq!(parse_go_duration("1h30m").unwrap(), 5_400_000_000_000);
        assert_eq!(parse_go_duration("1.5s").unwrap(), 1_500_000_000);
        assert_eq!(parse_go_duration("0").unwrap(), 0);
        assert_eq!(parse_go_duration("-0").unwrap(), 0);
        assert_eq!(parse_go_duration("1500us").unwrap(), 1_500_000);
        assert_eq!(parse_go_duration("1200µs").unwrap(), 1_200_000);
        assert!(parse_go_duration("abc").is_err());
        assert!(parse_go_duration("1e999h").is_err());
        assert!(parse_go_duration("").is_err());
    }

    #[test]
    fn duration_string_matches_go() {
        assert_eq!(go_duration_string(0), "0s");
        assert_eq!(go_duration_string(90_000_000_000), "1m30s");
        assert_eq!(go_duration_string(60_000_000_000), "1m0s");
        assert_eq!(go_duration_string(500_000_000), "500ms");
        assert_eq!(go_duration_string(1_500_000), "1.5ms");
        assert_eq!(go_duration_string(1_500), "1.5µs");
        assert_eq!(go_duration_string(-1_000_000_000), "-1s");
        assert_eq!(format_timeout_seconds(90.0), "1m30s");
    }
}
