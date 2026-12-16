use crate::config::user_data_dir;
use crate::migrations::{
    backup_database, check_database_status, migrate_database, restore_database, schema_status,
};
use anyhow::{Result, bail};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SERVICE: &str = "neuboxd.service";

#[derive(Debug, Clone)]
pub enum DbCommand {
    Status,
    Migrate,
    Check,
    Backup {
        output_dir: Option<String>,
    },
    Restore {
        input: String,
        output_dir: Option<String>,
    },
}

fn print_status(status: &crate::migrations::SchemaStatus) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(status)?);
    Ok(())
}

fn default_backup_dir(role: &str) -> PathBuf {
    let data = user_data_dir(role);
    data.parent()
        .map(Path::to_path_buf)
        .unwrap_or(data)
        .join("backups")
}

fn backup_dir_from_args(role: &str, output_dir: Option<&str>) -> PathBuf {
    let raw = match output_dir {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => env::var("NEU_BOX_BACKUP_DIR")
            .unwrap_or_default()
            .trim()
            .to_string(),
    };
    if raw.is_empty() {
        default_backup_dir(role)
    } else {
        crate::config::resolve_expanded(Path::new(&raw))
    }
}

fn service_active(service: &str) -> Result<bool> {
    match Command::new("systemctl")
        .args(["is-active", "--quiet", service])
        .status()
    {
        Ok(status) => Ok(status.success()),
        Err(err) => bail!("无法检查 {service} 状态: {err}"),
    }
}

pub fn run_database_command(command: &DbCommand, database: &std::path::Path) -> Result<i32> {
    match command {
        DbCommand::Status => {
            let status = schema_status(database)?;
            print_status(&status)?;
            Ok(0)
        }
        DbCommand::Migrate => {
            let status = migrate_database(database)?;
            print_status(&status)?;
            Ok(0)
        }
        DbCommand::Check => {
            let status = check_database_status(database)?;
            print_status(&status)?;
            Ok(0)
        }
        DbCommand::Backup { output_dir } => {
            let backup_dir = backup_dir_from_args("worker", output_dir.as_deref());
            let destination = backup_database(database, &backup_dir, "worker")?;
            println!("{}", destination.display());
            Ok(0)
        }
        DbCommand::Restore { input, output_dir } => {
            if service_active(SERVICE)? {
                bail!("{SERVICE} 仍在运行，请先执行 neubox node pause");
            }
            let backup_dir = backup_dir_from_args("worker", output_dir.as_deref());
            let safety =
                restore_database(database, std::path::Path::new(input), &backup_dir, "worker")?;
            if let Some(safety) = safety {
                println!("恢复前数据库备份: {}", safety.display());
            }
            println!("{}", database.display());
            Ok(0)
        }
    }
}
