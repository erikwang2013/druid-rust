use crate::config::{DenyOperation, WallConfig};
use crate::tokens::{
    bare_text, body_tokens, classify_tokens, denied_schema_tokens, has_into_file_clause,
    has_into_file_tokens, has_top_level_where, is_transaction_control, split_statements,
    strip_string_literals,
};
use druid_sql::ast::SQLStatement;

#[derive(Debug, Clone)]
pub struct WallCheckResult {
    pub allowed: bool,
    pub violations: Vec<Violation>,
}
impl WallCheckResult {
    pub fn pass() -> Self {
        WallCheckResult {
            allowed: true,
            violations: vec![],
        }
    }
    pub fn deny(msg: String) -> Self {
        WallCheckResult {
            allowed: false,
            violations: vec![Violation::new(&msg)],
        }
    }
}
#[derive(Debug, Clone)]
pub struct Violation {
    pub message: String,
}
impl Violation {
    pub fn new(msg: &str) -> Self {
        Violation {
            message: msg.into(),
        }
    }
}

pub struct WallChecker {
    config: WallConfig,
}

impl WallChecker {
    pub fn new(config: WallConfig) -> Self {
        WallChecker { config }
    }

    pub fn check(&self, sql: &str, stmt: &SQLStatement) -> WallCheckResult {
        if !self.config.enabled {
            return WallCheckResult::pass();
        }
        if sql.len() > self.config.max_sql_length {
            return WallCheckResult::deny(format!(
                "SQL len {} > max {}",
                sql.len(),
                self.config.max_sql_length
            ));
        }
        // 首关键字归类：TRUNCATE/ALTER/CREATE INDEX/GRANT/CALL 等 parser 未建模的语句
        // 在 AST 层没有对应类型，只有靠它才能命中 deny_operations
        if let Some(op) = Self::classify(sql) {
            let r = self.check_op(&op);
            if !r.allowed {
                return r;
            }
        }
        if let Some(v) = self.check_expr_rules(stmt) {
            return v;
        }
        match stmt {
            SQLStatement::Select(s) => self.check_select(sql, s),
            SQLStatement::Insert(_) => self.check_op(&DenyOperation::Insert),
            SQLStatement::Update(s) => self.check_update(s),
            SQLStatement::Delete(s) => self.check_delete(s),
            SQLStatement::CreateTable(_) => self.check_op(&DenyOperation::CreateTable),
            SQLStatement::DropObject(_) => self.check_op(&DenyOperation::DropTable),
        }
    }

    /// 完整检查：quick_check（纯文本预检）→ 解析 → 逐条 AST 检查；解析失败走 check_unparsable。
    /// 锁外可调用（WallFilter 两阶段检查用）。
    pub fn check_sql(&self, sql: &str) -> WallCheckResult {
        let quick = self.quick_check(sql);
        if !quick.allowed {
            return quick;
        }
        match druid_sql::parse_sql(sql) {
            Ok(stmts) => {
                let r = self.check_statement_count(stmts.len());
                if !r.allowed {
                    return r;
                }
                for s in &stmts {
                    let x = self.check(sql, s);
                    if !x.allowed {
                        return x;
                    }
                }
                WallCheckResult::pass()
            }
            Err(e) => {
                let preview: String = sql.chars().take(200).collect();
                tracing::warn!("Wall parse failed for '{}': {}", preview, e);
                self.check_unparsable(sql, &e)
            }
        }
    }

    /// 解析失败时的兜底判定（fail-closed，逐条语句 token 级检查）：
    /// 1) 按顶层分号切分，复用多语句策略
    /// 2) 每条语句分别归类（WITH 按顶层 DML 关键字）：命中 deny_operations → 拒绝
    /// 3) SELECT 命中 INTO OUTFILE / INTO DUMPFILE → 拒绝
    /// 4) UPDATE/DELETE 顶层没有 WHERE 且 update_delete_require_where → 拒绝
    /// 5) deny_unparsable（默认 true），或任一语句类型无法识别且配置了 deny_operations → 拒绝
    pub fn check_unparsable(&self, sql: &str, err: &str) -> WallCheckResult {
        if !self.config.enabled {
            return WallCheckResult::pass();
        }
        if sql.len() > self.config.max_sql_length {
            return WallCheckResult::deny(format!(
                "SQL len {} > max {}",
                sql.len(),
                self.config.max_sql_length
            ));
        }
        // 事务控制语句：parser 未建模且不承载可拒绝语义，精确形状匹配后放行
        if is_transaction_control(sql) {
            return WallCheckResult::pass();
        }
        let toks = body_tokens(sql);
        let stmts = split_statements(&toks);
        let count = self.check_statement_count(stmts.len());
        if !count.allowed {
            return count;
        }
        let mut saw_unknown = false;
        for stmt in &stmts {
            if let Some(hit) = denied_schema_tokens(stmt, &self.config.deny_schemas) {
                return WallCheckResult::deny(format!("forbidden schema: {}", hit));
            }
            let kind = classify_tokens(stmt);
            if let Some(ref op) = kind {
                if self.config.deny_operations.contains(op) {
                    return WallCheckResult::deny(format!("{} denied", op));
                }
            }
            match kind {
                Some(DenyOperation::Select) => {
                    if !self.config.select_into_outfile_allow && has_into_file_tokens(stmt) {
                        return WallCheckResult::deny("INTO OUTFILE denied".into());
                    }
                }
                Some(DenyOperation::Update)
                    if self.config.update_delete_require_where && !has_top_level_where(stmt) =>
                {
                    return WallCheckResult::deny("UPDATE without WHERE".into());
                }
                Some(DenyOperation::Delete)
                    if self.config.update_delete_require_where && !has_top_level_where(stmt) =>
                {
                    return WallCheckResult::deny("DELETE without WHERE".into());
                }
                None => saw_unknown = true,
                _ => {}
            }
        }
        let deny =
            self.config.deny_unparsable || (saw_unknown && !self.config.deny_operations.is_empty());
        if deny {
            return WallCheckResult::deny(format!("unparseable SQL: {}", err));
        }
        WallCheckResult::pass()
    }

    /// 多语句策略：allow_multi_statements=false（默认）时拒绝多条语句
    pub fn check_statement_count(&self, count: usize) -> WallCheckResult {
        if !self.config.enabled || count <= 1 || self.config.allow_multi_statements {
            WallCheckResult::pass()
        } else {
            WallCheckResult::deny(format!("multiple statements not allowed ({} found)", count))
        }
    }

    /// 按 SQL 首关键字归类语句类型（跳过注释）。
    /// parser 只建模了 SELECT/INSERT/UPDATE/DELETE/CREATE TABLE/DROP，
    /// 其余语句类型只能在这里归类才能被 deny_operations 覆盖。
    pub fn classify(sql: &str) -> Option<DenyOperation> {
        classify_tokens(&body_tokens(sql))
    }

    /// 函数黑名单 + schema 黑名单（递归遍历实现见 rules.rs）
    fn check_expr_rules(&self, stmt: &SQLStatement) -> Option<WallCheckResult> {
        crate::rules::check_expr_rules(stmt, &self.config.deny_functions, &self.config.deny_schemas)
    }

    fn check_op(&self, op: &DenyOperation) -> WallCheckResult {
        if self.config.deny_operations.contains(op) {
            WallCheckResult::deny(format!("{} denied", op))
        } else {
            WallCheckResult::pass()
        }
    }

    fn check_select(&self, sql: &str, _: &druid_sql::ast::SelectStatement) -> WallCheckResult {
        if self.config.deny_operations.contains(&DenyOperation::Select) {
            return WallCheckResult::deny("SELECT denied".into());
        }
        if !self.config.select_into_outfile_allow && has_into_file_clause(sql) {
            return WallCheckResult::deny("INTO OUTFILE denied".into());
        }
        WallCheckResult::pass()
    }

    fn check_update(&self, s: &druid_sql::ast::UpdateStatement) -> WallCheckResult {
        if self.config.deny_operations.contains(&DenyOperation::Update) {
            return WallCheckResult::deny("UPDATE denied".into());
        }
        if self.config.update_delete_require_where && s.where_clause.is_none() {
            return WallCheckResult::deny("UPDATE without WHERE".into());
        }
        WallCheckResult::pass()
    }

    fn check_delete(&self, s: &druid_sql::ast::DeleteStatement) -> WallCheckResult {
        if self.config.deny_operations.contains(&DenyOperation::Delete) {
            return WallCheckResult::deny("DELETE denied".into());
        }
        if self.config.update_delete_require_where && s.where_clause.is_none() {
            return WallCheckResult::deny("DELETE without WHERE".into());
        }
        WallCheckResult::pass()
    }

    pub fn quick_check(&self, sql: &str) -> WallCheckResult {
        if !self.config.enabled {
            return WallCheckResult::pass();
        }
        if sql.len() > self.config.max_sql_length {
            return WallCheckResult::deny("SQL too long".into());
        }
        // 两种 sql_mode 的分歧闸门：字符串边界无法确定时 fail-closed（其返回值不参与匹配）
        if let Err(reason) = strip_string_literals(sql) {
            return WallCheckResult::deny(format!("ambiguous string literal: {}", reason));
        }
        // 匹配文本一律由词法器 token 重建，见 bare_text 的 ⚠️ 说明
        let bare = bare_text(sql);
        // 函数名匹配忽略空白：SLEEP (1) 与 SLEEP(1) 同样拦截
        let compact: String = bare.chars().filter(|c| !c.is_whitespace()).collect();
        for func in &self.config.deny_functions {
            if compact.contains(&format!("{}(", func.to_lowercase())) {
                return WallCheckResult::deny(format!("forbidden function: {}", func));
            }
        }
        for kw in &self.config.deny_keywords {
            let kw_lower = kw.to_lowercase();
            if kw_lower.is_empty() {
                continue;
            }
            // 必须遍历所有出现位置：只看第一次命中会被诱饵标识符（my_union）挡住
            for (pos, _) in bare.match_indices(&kw_lower) {
                let before = pos == 0 || {
                    let c = bare.as_bytes()[pos - 1];
                    !c.is_ascii_alphanumeric() && c != b'_'
                };
                let after = {
                    let end = pos + kw_lower.len();
                    end >= bare.len() || {
                        let c = bare.as_bytes()[end];
                        !c.is_ascii_alphanumeric() && c != b'_'
                    }
                };
                if before && after {
                    return WallCheckResult::deny(format!("forbidden: {}", kw));
                }
            }
        }
        WallCheckResult::pass()
    }
}
