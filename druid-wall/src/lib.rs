pub mod checker;
pub mod config;
pub mod provider;
mod rules;
mod tokens;

use druid_core::DruidError;
use druid_filter::{Filter, FilterContext};
use std::sync::{Arc, Mutex};

pub use checker::WallChecker;
pub use config::{DenyOperation, WallConfig};
pub use provider::WallProvider;

pub struct WallFilter {
    /// 检查逻辑无状态，锁外执行；provider 只保护缓存与计数
    checker: Arc<WallChecker>,
    provider: Mutex<WallProvider>,
}

impl WallFilter {
    pub fn new(config: WallConfig) -> Self {
        let checker = Arc::new(WallChecker::new(config));
        WallFilter {
            provider: Mutex::new(WallProvider::with_checker(checker.clone(), 512)),
            checker,
        }
    }
    pub fn hit_rate(&self) -> f64 {
        self.provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hit_rate()
    }
}

impl Filter for WallFilter {
    fn name(&self) -> &'static str {
        "wall"
    }

    fn init(&mut self) -> Result<(), DruidError> {
        tracing::info!("WallFilter initialized");
        Ok(())
    }

    fn statement_execute_before(&self, ctx: &FilterContext) -> Result<(), DruidError> {
        if let Some(ref sql) = ctx.sql {
            // 两阶段：锁内查缓存 → 锁外完整检查（解析）→ 锁内写缓存，避免解析期间阻塞其它连接
            let cached = self
                .provider
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .begin_check(sql);
            let result = match cached {
                Some(r) => r,
                None => {
                    let r = self.checker.check_sql(sql);
                    self.provider
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .store_result(sql, r.clone());
                    r
                }
            };
            if !result.allowed {
                let msg = result
                    .violations
                    .first()
                    .map(|v| v.message.clone())
                    .unwrap_or("SQL denied".into());
                return Err(DruidError::Wall(msg));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_allow() {
        let f = WallFilter::new(WallConfig::default());
        let c = FilterContext::new("t").with_sql("SELECT id FROM users WHERE id=1");
        assert!(f.statement_execute_before(&c).is_ok());
    }
    #[test]
    fn test_deny() {
        let f = WallFilter::new(WallConfig::default());
        let c = FilterContext::new("t").with_sql("SELECT SLEEP(10)");
        assert!(matches!(
            f.statement_execute_before(&c),
            Err(DruidError::Wall(_))
        ));
    }
    #[test]
    fn test_no_sql_passes() {
        let f = WallFilter::new(WallConfig::default());
        let c = FilterContext::new("t"); // 无 SQL
        assert!(f.statement_execute_before(&c).is_ok());
    }
    #[test]
    fn test_deny_message_carried() {
        let f = WallFilter::new(WallConfig::default());
        let c = FilterContext::new("t").with_sql("SELECT SLEEP(10)");
        match f.statement_execute_before(&c) {
            Err(DruidError::Wall(msg)) => assert!(msg.contains("forbidden")),
            other => panic!("expected Wall error, got {:?}", other.map(|_| ())),
        }
    }
    #[test]
    fn test_wall_filter_hit_rate_and_name() {
        let f = WallFilter::new(WallConfig::default());
        assert_eq!(f.hit_rate(), 0.0);
        assert_eq!(f.name(), "wall");
        let c = FilterContext::new("t").with_sql("SELECT 1");
        f.statement_execute_before(&c).unwrap();
        f.statement_execute_before(&c).unwrap(); // 缓存命中
        assert_eq!(f.hit_rate(), 0.5);
    }
}
