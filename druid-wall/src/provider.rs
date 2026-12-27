use crate::checker::{WallCheckResult, WallChecker};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

pub struct WallProvider {
    checker: Arc<WallChecker>,
    cache: HashMap<String, WallCheckResult>,
    order: VecDeque<String>,
    pub hit_count: u64,
    pub check_count: u64,
    max_cache_size: usize,
}

impl WallProvider {
    pub fn new(checker: WallChecker, max_cache_size: usize) -> Self {
        Self::with_checker(Arc::new(checker), max_cache_size)
    }

    /// 与 WallFilter 共享同一个 checker（锁外执行 check_sql）
    pub fn with_checker(checker: Arc<WallChecker>, max_cache_size: usize) -> Self {
        WallProvider {
            checker,
            cache: HashMap::new(),
            order: VecDeque::new(),
            hit_count: 0,
            check_count: 0,
            max_cache_size,
        }
    }

    pub fn check(&mut self, sql: &str) -> WallCheckResult {
        if let Some(r) = self.begin_check(sql) {
            return r;
        }
        let result = self.checker.check_sql(sql);
        self.store_result(sql, result.clone());
        result
    }

    /// 两阶段检查第一步（锁内）：计数 + 查缓存；命中返回 Some
    pub(crate) fn begin_check(&mut self, sql: &str) -> Option<WallCheckResult> {
        self.check_count += 1;
        let hit = self.cache.get(sql).cloned();
        if hit.is_some() {
            self.hit_count += 1;
        }
        hit
    }

    /// 两阶段检查第二步（锁内）：写入未命中时算出的结果
    pub(crate) fn store_result(&mut self, sql: &str, result: WallCheckResult) {
        self.cache_insert(sql, result);
    }

    fn cache_insert(&mut self, sql: &str, result: WallCheckResult) {
        // 0 = 禁用缓存（与 PSCache 的语义一致）；并发双解析时只保留首次结果
        if self.max_cache_size == 0 || self.cache.contains_key(sql) {
            return;
        }
        if self.cache.len() >= self.max_cache_size {
            let evict_count = (self.max_cache_size / 2).max(1);
            for _ in 0..evict_count {
                if let Some(old) = self.order.pop_front() {
                    self.cache.remove(&old);
                }
            }
        }
        self.cache.insert(sql.into(), result);
        self.order.push_back(sql.to_string());
    }

    pub fn hit_rate(&self) -> f64 {
        if self.check_count == 0 {
            0.0
        } else {
            self.hit_count as f64 / self.check_count as f64
        }
    }
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.order.clear();
    }
    pub fn cache_size(&self) -> usize {
        self.cache.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WallConfig;

    fn provider(max: usize) -> WallProvider {
        WallProvider::new(WallChecker::new(WallConfig::default()), max)
    }

    #[test]
    fn test_cache() {
        let c = WallChecker::new(WallConfig::default());
        let mut p = WallProvider::new(c, 100);
        p.check("SELECT 1");
        p.check("SELECT 1");
        assert_eq!(p.hit_count, 1);
    }

    #[test]
    fn test_check_counts_and_hit_rate() {
        let mut p = provider(100);
        assert_eq!(p.hit_rate(), 0.0); // 空计数不除零
        p.check("SELECT 1");
        p.check("SELECT 1");
        p.check("SELECT 2");
        assert_eq!(p.check_count, 3);
        assert_eq!(p.hit_count, 1);
        assert!((p.hit_rate() - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn test_deny_result_is_cached() {
        let mut p = provider(100);
        let r = p.check("DROP TABLE users");
        assert!(!r.allowed);
        let r = p.check("DROP TABLE users"); // 缓存命中
        assert!(!r.allowed);
        assert_eq!(p.hit_count, 1);
    }

    #[test]
    fn test_parse_failure_is_denied_and_cached() {
        // 无法解析的 SQL：fail-closed 拒绝，且拒绝结果同样进缓存
        let mut p = provider(100);
        let r = p.check("NOT VALID SQL !!!");
        assert!(!r.allowed);
        assert!(r.violations[0].message.contains("unparseable"));
        let r = p.check("NOT VALID SQL !!!"); // 缓存命中
        assert!(!r.allowed);
        assert_eq!(p.hit_count, 1);
    }

    #[test]
    fn test_cache_eviction() {
        let mut p = provider(4);
        for i in 0..6 {
            p.check(&format!("SELECT {}", i));
        }
        // 超过容量时淘汰一半
        assert!(p.cache_size() <= 4);
        assert_eq!(p.order.len(), p.cache_size());
        // 最旧的条目已被淘汰：再次查询应 miss
        let before = p.hit_count;
        p.check("SELECT 0");
        assert_eq!(p.hit_count, before, "最旧条目应已被淘汰");
    }

    #[test]
    fn test_clear_cache() {
        let mut p = provider(100);
        p.check("SELECT 1");
        p.check("SELECT 1");
        p.clear_cache();
        assert_eq!(p.cache_size(), 0);
        assert_eq!(p.hit_count, 1); // 计数保留
        p.check("SELECT 1"); // 清空后重新缓存
        assert_eq!(p.cache_size(), 1);
    }

    #[test]
    fn test_cache_size_never_exceeds_max() {
        let mut p = provider(2);
        for i in 0..10 {
            p.check(&format!("SELECT {}", i));
            assert!(p.cache_size() <= 2);
        }
    }

    #[test]
    fn test_zero_cache_size_disables_cache() {
        let mut p = provider(0);
        p.check("SELECT 1");
        p.check("SELECT 1");
        assert_eq!(p.cache_size(), 0);
        assert_eq!(p.hit_count, 0);
    }
}
