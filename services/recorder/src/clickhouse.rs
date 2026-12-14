//! Minimal ClickHouse HTTP client: DDL and JSONEachRow inserts.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::ClickHouseConfig;

const SCHEMA: &str = include_str!("schema.sql");

#[derive(Debug, Clone)]
pub struct ClickHouse {
    http: reqwest::Client,
    url: String,
    database: String,
    user: String,
    password: Option<String>,
}

impl ClickHouse {
    pub fn new(cfg: &ClickHouseConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            // ClickHouse lives on the internal network; never route it through HTTPS_PROXY.
            .no_proxy()
            .build()?;
        Ok(Self {
            http,
            url: cfg.url.trim_end_matches('/').to_owned(),
            database: cfg.database.clone(),
            user: cfg.user.clone(),
            password: cfg.password.clone(),
        })
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    fn request(&self) -> reqwest::RequestBuilder {
        let mut req = self.http.post(&self.url).header("X-ClickHouse-User", &self.user);
        if let Some(pw) = &self.password {
            req = req.header("X-ClickHouse-Key", pw);
        }
        req
    }

    /// Run one statement and return the response body.
    pub async fn execute(&self, sql: &str) -> Result<String> {
        let resp = self.request().body(sql.to_owned()).send().await.context("clickhouse request failed")?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            bail!("clickhouse error {status}: {}", body.trim());
        }
        Ok(body)
    }

    /// Create the database and tables if missing.
    pub async fn migrate(&self) -> Result<()> {
        for stmt in schema_statements(&self.database) {
            self.execute(&stmt).await.with_context(|| format!("migration failed: {}", first_line(&stmt)))?;
        }
        Ok(())
    }

    /// Insert pre-serialized JSON rows. Retrying with the same `dedup_token` and the same rows
    /// is safe: ClickHouse drops a block it has already stored.
    pub async fn insert_json(&self, table: &str, rows: &[String], dedup_token: &str) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let query = format!("INSERT INTO {}.{} FORMAT JSONEachRow", self.database, table);
        let resp = self
            .request()
            .query(&[("query", query.as_str()), ("insert_deduplication_token", dedup_token)])
            .body(rows.join("\n"))
            .send()
            .await
            .context("clickhouse insert request failed")?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("clickhouse insert into {table} failed {status}: {}", body.trim());
        }
        Ok(())
    }
}

/// Split the schema into executable statements (comments stripped, `{db}` substituted).
fn schema_statements(db: &str) -> Vec<String> {
    let without_comments: String =
        SCHEMA.lines().filter(|l| !l.trim_start().starts_with("--")).collect::<Vec<_>>().join("\n");
    without_comments.split(';').map(|s| s.trim().replace("{db}", db)).filter(|s| !s.is_empty()).collect()
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_splits_into_statements() {
        let stmts = schema_statements("hl_test");
        assert_eq!(stmts.len(), 6);
        assert_eq!(stmts[0], "CREATE DATABASE IF NOT EXISTS hl_test");
        assert!(stmts.iter().all(|s| !s.contains("{db}") && !s.contains("--")));
        assert!(stmts[1].starts_with("CREATE TABLE IF NOT EXISTS hl_test.trades"));
    }
}
