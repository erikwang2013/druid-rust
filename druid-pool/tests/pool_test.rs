//! 连接池生命周期测试：借用归还、校验、驱逐、KeepAlive、关闭与销毁

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::{cfg, wait_until, MockDriver};
use druid_core::DruidError;
use druid_filter::Filter;
use druid_pool::driver::{Connection, Driver};
use druid_pool::DruidDataSource;

#[tokio::test]
async fn test_init_twice_fails() {
    let ds = DruidDataSource::new(MockDriver::new(), cfg("mock://a"));
    assert!(ds.init().await.is_ok());
    let err = ds.init().await.unwrap_err();
    assert!(err.to_string().contains("already initialized"));
}

#[tokio::test]
async fn test_init_after_close_fails() {
    let ds = DruidDataSource::new(MockDriver::new(), cfg("mock://a"));
    ds.init().await.unwrap();
    ds.close().await.unwrap();
    // 关闭后 init 不得往已关闭池塞连接、也不得启动无人可停的循环
    let err = ds.init().await.unwrap_err();
    assert!(err.to_string().contains("closed"), "实际: {err}");
    assert_eq!(ds.idle_count(), 0);
}

#[tokio::test]
async fn test_get_connection_before_init_fails() {
    let ds = DruidDataSource::new(MockDriver::new(), cfg("mock://a"));
    let err = ds.get_connection().await.err().unwrap();
    assert!(err.to_string().contains("not initialized"));
}

#[tokio::test]
async fn test_borrow_return_cycle_and_metrics() {
    let ds = DruidDataSource::new(MockDriver::new(), cfg("mock://a"));
    ds.init().await.unwrap();

    let g1 = ds.get_connection().await.unwrap();
    assert_eq!(ds.active_count(), 1);
    assert_eq!(ds.idle_count(), 0);
    drop(g1);
    assert_eq!(ds.active_count(), 0);
    assert_eq!(ds.idle_count(), 1);

    // 第二次借用命中空闲池：不新建连接
    let g2 = ds.get_connection().await.unwrap();
    assert_eq!(ds.metrics().create_count(), 1);
    assert_eq!(ds.metrics().borrow_count(), 2);
    assert_eq!(ds.metrics().cache_hit_count(), 1);
    drop(g2);
    assert_eq!(ds.active_count(), 0);
    assert_eq!(ds.idle_count(), 1);
}

#[tokio::test]
async fn test_max_lifetime_expiry_on_borrow() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.max_lifetime_ms = 20;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 1);

    // 空闲超过 max_lifetime 后借用 → 过期连接被销毁并新建
    tokio::time::sleep(Duration::from_millis(60)).await;
    let g = ds.get_connection().await.unwrap();
    assert_eq!(ds.metrics().create_count(), 2);
    assert_eq!(ds.metrics().destroy_count(), 1);
    assert_eq!(ds.metrics().cache_hit_count(), 0);
    drop(g);
    wait_until("过期连接被物理关闭", || {
        closed.load(Ordering::SeqCst) == 1
    })
    .await;
}

/// max_lifetime 按物理创建时刻判定：频繁借还的热点连接同样会到期回收
#[tokio::test]
async fn test_hot_connection_recycled_by_created_at() {
    let mut c = cfg("mock://a");
    c.max_lifetime_ms = 50;
    let ds = DruidDataSource::new(MockDriver::new(), c);
    ds.init().await.unwrap();

    // 借还之间只等 20ms：最近使用时刻一直在刷新，但创建时刻没变
    for _ in 0..4 {
        let g = ds.get_connection().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(g);
    }
    assert!(
        ds.metrics().create_count() >= 2,
        "热点连接应因超过 max_lifetime 被回收重建，实际 create={}",
        ds.metrics().create_count()
    );
    assert!(ds.metrics().destroy_count() >= 1);
}

#[tokio::test]
async fn test_test_on_borrow_failure_closes_connection() {
    let driver = MockDriver::new();
    driver.validate_ok.store(false, Ordering::SeqCst);
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1; // 复用空闲连接才会触发借用校验（新建连接跳过校验）
    c.test_on_borrow = true; // 本测试需要借用校验
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    assert!(ds.get_connection().await.is_err());
    assert_eq!(ds.active_count(), 0);
    assert_eq!(ds.metrics().waiting(), 0);
    assert_eq!(ds.metrics().destroy_count(), 1);
    // 校验失败的连接必须被 close
    wait_until("校验失败的连接被关闭", || {
        closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(ds.idle_count(), 0);
}

#[tokio::test]
async fn test_test_on_return_failure_destroys_connection() {
    let driver = MockDriver::new();
    driver.validate_ok.store(false, Ordering::SeqCst);
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.test_on_return = true;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    let g = ds.get_connection().await.unwrap();
    drop(g); // 归还校验失败 → 连接被销毁而不是回到空闲池
    wait_until("归还校验失败的连接被销毁", || {
        ds.metrics().destroy_count() == 1
    })
    .await;
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(ds.active_count(), 0);
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_close_closes_idle_connections_and_rejects_borrows() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 2;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    ds.close().await.unwrap();
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(closed.load(Ordering::SeqCst), 2); // 空闲连接同步关闭

    let err = ds.get_connection().await.err().unwrap();
    assert!(err.to_string().contains("closed"));
}

#[tokio::test]
async fn test_guard_dropped_after_close_closes_connection() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    let g = ds.get_connection().await.unwrap();
    ds.close().await.unwrap();
    drop(g); // close 之后归还 → 连接被关闭而非回池
    wait_until("归还的连接被关闭", || {
        closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(ds.idle_count(), 0);
}

#[tokio::test]
async fn test_eviction_loop_evicts_idle_connections() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 2;
    c.time_between_eviction_runs_ms = 20;
    c.min_evictable_idle_time_ms = 1;
    c.max_evictable_idle_time_ms = 1;
    c.min_idle = 0;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 2);

    wait_until("驱逐循环清空空闲连接", || ds.idle_count() == 0).await;
    assert!(ds.metrics().destroy_count() >= 2);
    assert!(closed.load(Ordering::SeqCst) >= 2);
    ds.close().await.unwrap(); // 终止后台循环
}

#[tokio::test]
async fn test_keepalive_evicts_invalid_idle_connections() {
    let driver = MockDriver::new();
    driver.validate_ok.store(false, Ordering::SeqCst);
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.keep_alive = true;
    c.keep_alive_between_time_ms = 20;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 1);

    wait_until("KeepAlive 驱逐无效空闲连接", || {
        ds.idle_count() == 0
    })
    .await;
    // 驱逐必须同步更新指标并通告 filter chain
    assert_eq!(ds.metrics().idle(), 0);
    assert!(ds.metrics().destroy_count() >= 1);
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    ds.close().await.unwrap();
}

/// KeepAlive 校验在途的连接**不可被业务借走**：与借用路径走同一套状态语义
/// （取许可 → 计入 active → 摘出 idle）。业务借用只能拿到另一条物理连接，
/// 校验失败只销毁被校验的那条，业务连接完好可用。
#[tokio::test]
async fn test_keepalive_validating_connection_is_not_borrowable() {
    let mut driver = MockDriver::new();
    driver.validate_ok.store(false, Ordering::SeqCst);
    driver.validate_latency = Duration::from_millis(400); // 拉长校验窗口：给「观测摘出」留足余量，避免调度抖动变 flaky
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.keep_alive = true;
    c.keep_alive_between_time_ms = 20;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    // init 回填 1 条；此刻 KeepAlive 首轮 tick 可能已把它摘出校验，
    // 故只断言「池内共 1 条物理连接」（单锁快照，两种状态都成立）
    assert_eq!(ds.pool_size(), 1);

    // 等 KeepAlive 把唯一那条空闲连接摘出并进入 400ms 校验：
    // 摘出期间它计入 active、不再出现在 idle（借用方与 close() 都看得见）
    wait_until("KeepAlive 摘出空闲连接", || {
        ds.active_count() == 1 && ds.idle_count() == 0
    })
    .await;

    // 校验仍在途时借用：拿到的必须是**另一条**物理连接（init 建成的是 1 号）
    let g = ds.get_connection().await.unwrap();
    assert_ne!(
        g.connection().connection_id(),
        1,
        "业务借用拿到了正在被 KeepAlive 校验的连接"
    );

    // 校验失败：被校验的那条被销毁，业务连接完好可用
    wait_until("校验失败的空闲连接被销毁", || {
        closed.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(
        !g.connection().closed.load(Ordering::SeqCst),
        "业务正在使用的连接不能被 KeepAlive 关闭"
    );
    assert!(g.execute("SELECT 1").await.is_ok()); // 连接仍然可用

    // 持着业务连接关闭数据源：归还时发现池已关闭 → 直接物理销毁（不入 idle）
    ds.close().await.unwrap();
    drop(g);
    wait_until("归还到已关闭池的连接应被物理销毁", || {
        closed.load(Ordering::SeqCst) == 2
    })
    .await;
}

/// 未显式 close 就丢弃数据源：后台任务停止，空闲连接被关闭
#[tokio::test]
async fn test_datasource_drop_closes_idle_connections() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 2;
    {
        let ds = DruidDataSource::new(driver, c);
        ds.init().await.unwrap();
        assert_eq!(ds.idle_count(), 2);
    } // Drop
    wait_until("Drop 后空闲连接被关闭", || {
        closed.load(Ordering::SeqCst) == 2
    })
    .await;
}

/// initial_size 超过 max_active：init 直接拒绝，不再静默钳制/浪费物理连接
#[tokio::test]
async fn test_initial_size_over_max_active_rejected() {
    let mut c = cfg("mock://a");
    c.initial_size = 10;
    c.max_active = 2;
    let ds = DruidDataSource::new(MockDriver::new(), c);

    let err = ds.init().await.unwrap_err();
    assert!(
        matches!(err, DruidError::Config(_)),
        "应返回配置错误，实际: {err:?}"
    );
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(ds.metrics().create_count(), 0, "非法配置下不得建连");

    // 未进入已初始化状态：改正配置后仍可 init
    let mut c2 = cfg("mock://b");
    c2.initial_size = 2;
    c2.max_active = 2;
    let ds2 = DruidDataSource::new(MockDriver::new(), c2);
    ds2.init().await.unwrap();
    assert_eq!(ds2.idle_count(), 2);
}

/// 安全配置的静默失效：`config.filters` 未接线，必须在 init 硬报错而不是只打日志
///
/// 旧行为：`filters = ["wall"]` 是空操作——用户以为防火墙生效了，`DROP TABLE` 照样到驱动。
#[tokio::test]
async fn test_config_filters_rejected_at_init() {
    let mut c = cfg("mock://a");
    c.filters = vec!["wall".into()];
    let ds = DruidDataSource::new(MockDriver::new(), c);

    let err = ds.init().await.unwrap_err();
    assert!(
        matches!(err, DruidError::Config(_)),
        "应返回配置错误，实际: {err:?}"
    );
    assert!(
        err.to_string().contains("with_filters"),
        "错误信息必须指出替代 API: {err}"
    );
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(ds.metrics().create_count(), 0, "拒绝配置时不得建连");
    assert!(
        ds.get_connection().await.is_err(),
        "被拒的配置不得留下半初始化状态"
    );

    // 改用 with_filters 注入即可正常启用（同一份 config 带 filters 字段也能跑通）
    let mut c2 = cfg("mock://b");
    c2.filters.clear();
    let ds2 = DruidDataSource::with_filters(MockDriver::new(), c2, vec![]);
    ds2.init().await.unwrap();
    assert_eq!(ds2.filter_chain().len(), 0);
}

/// 其余非法配置同样在 init 被 validate() 拦下
#[tokio::test]
async fn test_invalid_configs_rejected_at_init() {
    for (mut c, want) in [
        (cfg("mock://a"), "max_active is 0"),
        (cfg("mock://b"), "min_idle > max_active"),
        (cfg("mock://c"), "connect_timeout_secs is 0"),
    ] {
        match want {
            "max_active is 0" => c.max_active = 0,
            "min_idle > max_active" => {
                c.max_active = 2;
                c.min_idle = 3;
            }
            _ => c.connect_timeout_secs = 0,
        }
        let ds = DruidDataSource::new(MockDriver::new(), c);
        let err = ds.init().await.unwrap_err();
        assert!(matches!(err, DruidError::Config(_)), "{want}: {err:?}");
        assert!(err.to_string().contains(want), "错误信息应说明原因: {err}");
    }
}

/// validation_query_timeout_secs 生效：校验挂起时按超时失败
#[tokio::test]
async fn test_validation_query_timeout_effective() {
    let mut driver = MockDriver::new();
    driver.validate_latency = Duration::from_secs(5);
    let mut c = cfg("mock://a");
    c.initial_size = 1; // 复用空闲连接才会触发借用校验
    c.test_on_borrow = true;
    c.validation_query_timeout_secs = 1;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    let start = Instant::now();
    let err = ds.get_connection().await.err().unwrap();
    let elapsed = start.elapsed();
    assert!(err.to_string().contains("timeout"), "实际: {err}");
    assert!(elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(3));
    assert_eq!(ds.active_count(), 0);
    assert_eq!(ds.metrics().waiting(), 0);
}

/// init 预热期间并发借用必须被拒（not initialized），物理连接数不得超过 max_active
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_init_fill_blocks_concurrent_borrow_and_caps_connections() {
    let mut driver = MockDriver::new();
    driver.connect_latency = Duration::from_millis(50);
    let mut c = cfg("mock://a");
    c.initial_size = 4;
    c.max_active = 4;
    let ds = Arc::new(DruidDataSource::new(driver, c));

    let ds_init = ds.clone();
    let init = tokio::spawn(async move { ds_init.init().await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    // 预热在途：并发借用不得另建连接
    for _ in 0..4 {
        let err = ds.get_connection().await.err().unwrap();
        assert!(err.to_string().contains("not initialized"), "{err}");
    }
    init.await.unwrap().unwrap();

    assert_eq!(ds.idle_count(), 4);
    assert_eq!(ds.metrics().create_count(), 4);
    assert!(ds.pool_size() <= ds.max_active());
    let g = ds.get_connection().await.unwrap(); // init 完成后正常借用
    drop(g);
    ds.close().await.unwrap();
}

/// 预热建连失败不得被静默吞掉：init 返回错误、无残留连接、可重试
#[tokio::test]
async fn test_init_propagates_connect_failure_and_allows_retry() {
    let driver = MockDriver::new();
    let fail = driver.connect_fail.clone();
    fail.store(true, Ordering::SeqCst);
    let mut c = cfg("mock://a");
    c.initial_size = 3;
    let ds = DruidDataSource::new(driver, c);

    let err = ds.init().await.unwrap_err();
    assert!(err.to_string().contains("connect refused"), "{err}");
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(ds.metrics().create_count(), 0);
    assert!(
        ds.get_connection().await.is_err(),
        "失败的 init 不得放行借用"
    );

    // 恢复后允许重试 init
    fail.store(false, Ordering::SeqCst);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 3);
    assert_eq!(ds.metrics().create_count(), 3);
}

struct FailAfterDriver {
    connects: AtomicU64,
    fail_after: u64,
    closed: Arc<AtomicU64>,
}

#[async_trait]
impl Driver for FailAfterDriver {
    type Connection = common::MockConn;
    async fn connect(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<Duration>,
    ) -> Result<common::MockConn, DruidError> {
        let n = self.connects.fetch_add(1, Ordering::SeqCst);
        if n >= self.fail_after {
            return Err(DruidError::Pool("connect refused".into()));
        }
        Ok(common::MockConn {
            id: n + 1,
            closed: AtomicBool::new(false),
            driver_closed: self.closed.clone(),
            exec_calls: Arc::new(AtomicU64::new(0)),
            query_calls: Arc::new(AtomicU64::new(0)),
            fail_execute: Arc::new(AtomicBool::new(false)),
        })
    }
    fn name(&self) -> &'static str {
        "FailAfterDriver"
    }
    async fn validate(&self, _: &common::MockConn) -> Result<(), DruidError> {
        Ok(())
    }
}

/// 预热中途失败：已创建的连接必须关闭并记账（create == destroy），幂等无残留
#[tokio::test]
async fn test_init_partial_failure_cleans_up_created_connections() {
    let closed = Arc::new(AtomicU64::new(0));
    let driver = FailAfterDriver {
        connects: AtomicU64::new(0),
        fail_after: 1,
        closed: closed.clone(),
    };
    let mut c = cfg("mock://a");
    c.initial_size = 3;
    let ds = DruidDataSource::new(driver, c);

    let err = ds.init().await.unwrap_err();
    assert!(err.to_string().contains("connect refused"), "{err}");
    assert_eq!(ds.idle_count(), 0);
    assert_eq!(ds.metrics().create_count(), 1);
    assert_eq!(ds.metrics().destroy_count(), 1);
    assert_eq!(closed.load(Ordering::SeqCst), 1, "残留连接必须物理关闭");
    assert!(ds.get_connection().await.is_err());
}

/// 新连接跳过借用校验；复用的空闲连接才触发 validate
#[tokio::test]
async fn test_on_borrow_skips_fresh_and_validates_reused() {
    let driver = MockDriver::new();
    let validates = driver.validate_count.clone();
    let mut c = cfg("mock://a");
    c.test_on_borrow = true;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();

    let g = ds.get_connection().await.unwrap();
    assert_eq!(validates.load(Ordering::SeqCst), 0, "新连接不借用校验");
    drop(g);

    let g = ds.get_connection().await.unwrap();
    assert_eq!(validates.load(Ordering::SeqCst), 1, "复用连接必须校验");
    drop(g);
    assert_eq!(ds.metrics().create_count(), 1);
    assert_eq!(ds.metrics().destroy_count(), 0);
}

/// connection_properties 经 connect_with_properties 透传给驱动
#[tokio::test]
async fn test_connection_properties_passed_to_driver() {
    let driver = MockDriver::new();
    let seen = driver.seen_properties.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.connection_properties = vec!["charset=utf8mb4".into(), "useSSL=false".into()];
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["charset=utf8mb4".to_string(), "useSSL=false".to_string()]
    );
    let _g = ds.get_connection().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2, "复用连接不得重复建连");
}

/// 配置 validation_query 后校验走 Connection::query，而非 driver.validate
#[tokio::test]
async fn test_validation_query_uses_connection_query() {
    let driver = MockDriver::new();
    let validates = driver.validate_count.clone();
    let queries = driver.query_calls.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.test_on_borrow = true;
    c.validation_query = Some("SELECT 1".into());
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(queries.load(Ordering::SeqCst), 0);

    let _g = ds.get_connection().await.unwrap();
    assert_eq!(
        queries.load(Ordering::SeqCst),
        1,
        "验证 SQL 应走 Connection::query"
    );
    assert_eq!(
        validates.load(Ordering::SeqCst),
        0,
        "配置了验证 SQL 就不应再调 driver.validate"
    );
}

struct FailInitFilter;
impl Filter for FailInitFilter {
    fn init(&mut self) -> Result<(), DruidError> {
        Err(DruidError::Config("policy load failed".into()))
    }
}

/// with_filters 注入的 Filter 初始化失败必须由 init() 报错（fail-closed）
#[tokio::test]
async fn test_with_filters_init_failure_is_reported_at_init() {
    let ds = DruidDataSource::with_filters(
        MockDriver::new(),
        cfg("mock://a"),
        vec![Box::new(FailInitFilter) as Box<dyn Filter>],
    );
    let err = ds.init().await.unwrap_err();
    assert!(matches!(err, DruidError::Config(_)), "{err:?}");
    assert!(err.to_string().contains("policy load failed"), "{err}");
    assert!(
        ds.get_connection().await.is_err(),
        "Filter 初始化失败的数据源不得放行借用"
    );
}

/// min_idle 由驱逐循环维持：initial_size 小于 min_idle 时后台补建
#[tokio::test]
async fn test_min_idle_refilled_by_eviction_loop() {
    let mut c = cfg("mock://a");
    c.initial_size = 0;
    c.min_idle = 2;
    c.max_active = 4;
    c.time_between_eviction_runs_ms = 20;
    let ds = DruidDataSource::new(MockDriver::new(), c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 0);

    wait_until("min_idle 补建到 2", || ds.idle_count() == 2).await;
    assert_eq!(ds.metrics().create_count(), 2);
    assert!(ds.pool_size() <= ds.max_active());
    ds.close().await.unwrap();
}

/// min_idle 驻留连接也受绝对寿命约束：超过 max_lifetime 被驱逐并补建新连接
#[tokio::test]
async fn test_min_idle_connections_evicted_by_max_lifetime_and_refilled() {
    let driver = MockDriver::new();
    let closed = driver.closed.clone();
    let mut c = cfg("mock://a");
    c.initial_size = 2;
    c.min_idle = 2;
    c.max_active = 4;
    c.max_lifetime_ms = 40;
    c.time_between_eviction_runs_ms = 20;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 2);

    wait_until("min_idle 驻留连接按 max_lifetime 回收重建", || {
        ds.metrics().create_count() >= 4
    })
    .await;
    assert!(ds.pool_size() <= ds.max_active());
    ds.close().await.unwrap();
    wait_until("关闭后销毁与物理关闭收敛", || {
        closed.load(Ordering::SeqCst) == ds.metrics().destroy_count()
    })
    .await;
}

/// min_evictable_idle_time_ms 已接线：高于 min_idle 的空闲连接按它驱逐，而非等 max_evictable
#[tokio::test]
async fn test_min_evictable_evicts_before_max_evictable() {
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.time_between_eviction_runs_ms = 20;
    c.min_evictable_idle_time_ms = 10;
    c.max_evictable_idle_time_ms = 600_000;
    let ds = DruidDataSource::new(MockDriver::new(), c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 1);

    wait_until("按 min_evictable 驱逐空闲连接", || {
        ds.idle_count() == 0
    })
    .await;
    assert_eq!(ds.metrics().destroy_count(), 1);
    ds.close().await.unwrap();
}

/// KeepAlive 校验销毁空闲连接后，驱逐循环把空闲数补回 min_idle
#[tokio::test]
async fn test_min_idle_refilled_after_keepalive_evicts() {
    let driver = MockDriver::new();
    driver.validate_ok.store(false, Ordering::SeqCst);
    let mut c = cfg("mock://a");
    c.initial_size = 1;
    c.min_idle = 1;
    c.max_active = 3;
    c.keep_alive = true;
    c.keep_alive_between_time_ms = 15;
    c.time_between_eviction_runs_ms = 15;
    let ds = DruidDataSource::new(driver, c);
    ds.init().await.unwrap();
    assert_eq!(ds.idle_count(), 1);

    wait_until("校验销毁后 min_idle 补建", || {
        ds.metrics().create_count() >= 3
    })
    .await;
    assert!(ds.pool_size() <= ds.max_active());
    ds.close().await.unwrap();
    wait_until("关闭后销毁与创建收敛", || {
        ds.metrics().create_count() == ds.metrics().destroy_count()
    })
    .await;
}
