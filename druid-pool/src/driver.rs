use druid_core::DruidError;
use std::fmt::Debug;
use std::time::Duration;

/// 数据库驱动接口 — Rust 版 JDBC 抽象
///
/// 各数据库实现此 trait 以提供真实的数据库连接。
// async-trait 0.1 在 Rust 1.99+ 生成的 #[must_use] 与 Result 自带的 must_use 重复；
// 这是宏展开产生的 false positive，无法在源码里删除。
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Driver: Send + Sync + 'static {
    type Connection: Connection;

    /// 创建新连接
    async fn connect(
        &self,
        url: &str,
        username: &str,
        password: &str,
        timeout: Option<Duration>,
    ) -> Result<Self::Connection, DruidError>;

    /// 带连接属性的建连入口：默认忽略 `properties` 并转发给 [`Driver::connect`]，
    /// 需要透传连接属性的驱动覆写本方法。
    async fn connect_with_properties(
        &self,
        url: &str,
        username: &str,
        password: &str,
        timeout: Option<Duration>,
        _properties: &[String],
    ) -> Result<Self::Connection, DruidError> {
        self.connect(url, username, password, timeout).await
    }

    /// 驱动名称
    fn name(&self) -> &'static str;

    /// 验证连接是否有效
    async fn validate(&self, conn: &Self::Connection) -> Result<(), DruidError>;
}

/// 数据库连接 trait
// 同上：async-trait 宏展开产生的重复 must_use。
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Connection: Send + Sync + Debug + 'static {
    /// 执行 SQL 查询
    async fn execute(&self, sql: &str) -> Result<u64, DruidError>;

    /// 执行查询并获取结果（简化的 rows）
    async fn query(&self, sql: &str) -> Result<Vec<Vec<String>>, DruidError>;

    /// 关闭连接
    async fn close(&self) -> Result<(), DruidError>;

    /// 检查连接是否存活
    async fn ping(&self) -> Result<(), DruidError>;

    /// 获取连接 ID
    fn connection_id(&self) -> u64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct MockConn {
        id: u64,
    }

    #[async_trait::async_trait]
    impl Connection for MockConn {
        async fn execute(&self, _: &str) -> Result<u64, DruidError> {
            Ok(7)
        }
        async fn query(&self, _: &str) -> Result<Vec<Vec<String>>, DruidError> {
            Ok(vec![vec!["a".into()]])
        }
        async fn close(&self) -> Result<(), DruidError> {
            Ok(())
        }
        async fn ping(&self) -> Result<(), DruidError> {
            Ok(())
        }
        fn connection_id(&self) -> u64 {
            self.id
        }
    }

    struct MockDriver;

    #[async_trait::async_trait]
    impl Driver for MockDriver {
        type Connection = MockConn;
        async fn connect(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Option<Duration>,
        ) -> Result<MockConn, DruidError> {
            Ok(MockConn { id: 42 })
        }
        fn name(&self) -> &'static str {
            "MockDriver"
        }
        async fn validate(&self, _: &MockConn) -> Result<(), DruidError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_driver_connection_contract() {
        let driver = MockDriver;
        let conn = driver
            .connect("url", "u", "p", Some(Duration::from_secs(1)))
            .await
            .unwrap();
        assert_eq!(driver.name(), "MockDriver");
        assert_eq!(conn.connection_id(), 42);
        assert!(driver.validate(&conn).await.is_ok());
        assert!(conn.ping().await.is_ok());
        assert_eq!(conn.execute("SELECT 1").await.unwrap(), 7);
        assert_eq!(
            conn.query("SELECT 1").await.unwrap(),
            vec![vec!["a".to_string()]]
        );
        assert!(conn.close().await.is_ok());
    }

    #[tokio::test]
    async fn test_connect_error_propagates() {
        struct FailingDriver;
        #[async_trait::async_trait]
        impl Driver for FailingDriver {
            type Connection = MockConn;
            async fn connect(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<Duration>,
            ) -> Result<MockConn, DruidError> {
                Err(DruidError::Pool("connect refused".into()))
            }
            fn name(&self) -> &'static str {
                "FailingDriver"
            }
            async fn validate(&self, _: &MockConn) -> Result<(), DruidError> {
                Ok(())
            }
        }
        let err = FailingDriver
            .connect("url", "u", "p", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("connect refused"));
    }

    #[tokio::test]
    async fn test_connect_with_properties_default_and_override() {
        // 默认实现忽略 properties 并转发 connect
        let conn = MockDriver
            .connect_with_properties("url", "u", "p", None, &["charset=utf8".into()])
            .await
            .unwrap();
        assert_eq!(conn.connection_id(), 42);

        struct PropsDriver {
            seen: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Driver for PropsDriver {
            type Connection = MockConn;
            async fn connect(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<Duration>,
            ) -> Result<MockConn, DruidError> {
                unreachable!("覆写 connect_with_properties 后不应走默认转发")
            }
            fn name(&self) -> &'static str {
                "PropsDriver"
            }
            async fn validate(&self, _: &MockConn) -> Result<(), DruidError> {
                Ok(())
            }
            async fn connect_with_properties(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<Duration>,
                properties: &[String],
            ) -> Result<MockConn, DruidError> {
                *self.seen.lock().unwrap() = properties.to_vec();
                Ok(MockConn { id: 7 })
            }
        }
        let driver = PropsDriver {
            seen: std::sync::Mutex::new(vec![]),
        };
        let conn = driver
            .connect_with_properties("url", "u", "p", None, &["useSSL=false".into()])
            .await
            .unwrap();
        assert_eq!(conn.connection_id(), 7);
        assert_eq!(
            *driver.seen.lock().unwrap(),
            vec!["useSSL=false".to_string()]
        );
    }
}
