use crate::ast::*;
use std::collections::{HashMap, HashSet};

/// Schema 统计访问器 — 提取 SQL 中引用的表名和列名
#[derive(Debug, Default)]
pub struct SchemaVisitor {
    /// 表名集合
    pub tables: HashSet<String>,
    /// 表名 -> 列名集合
    pub columns: HashMap<String, HashSet<String>>,
}

/// 与 `visit_table_ref` 一致的表名约定：带 schema 时存 `schema.name`
fn full_name(schema: &Option<String>, name: &str) -> String {
    match schema {
        Some(s) => format!("{s}.{name}"),
        None => name.to_string(),
    }
}

impl SchemaVisitor {
    pub fn new() -> Self {
        SchemaVisitor {
            tables: HashSet::new(),
            columns: HashMap::new(),
        }
    }

    /// 访问 SELECT 语句
    pub fn visit_select(&mut self, stmt: &SelectStatement) {
        for cte in &stmt.with_cte {
            self.visit_select(&cte.query);
        }
        if let Some(ref from) = stmt.from {
            self.visit_table_ref(from);
        }
        for join in &stmt.joins {
            self.visit_table_ref(&join.table);
            self.visit_expr(&join.on, "");
        }
        for col in &stmt.columns {
            self.visit_select_item(col);
        }
        if let Some(ref where_clause) = stmt.where_clause {
            self.visit_expr(where_clause, "");
        }
        for expr in &stmt.group_by {
            self.visit_expr(expr, "");
        }
        // HAVING / LIMIT / OFFSET 同样引用列和子查询，漏访会让权限/血缘分析漏检
        if let Some(ref having) = stmt.having {
            self.visit_expr(having, "");
        }
        for item in &stmt.order_by {
            self.visit_expr(&item.expr, "");
        }
        if let Some(ref limit) = stmt.limit {
            self.visit_expr(limit, "");
        }
        if let Some(ref offset) = stmt.offset {
            self.visit_expr(offset, "");
        }
    }

    /// 访问 INSERT 语句
    pub fn visit_insert(&mut self, stmt: &InsertStatement) {
        let table = full_name(&stmt.schema, &stmt.table);
        self.tables.insert(table.clone());
        for col in &stmt.columns {
            self.add_column(&table, col);
        }
        // VALUES 里的表达式可能含子查询（INSERT INTO t VALUES ((SELECT max(id) FROM u))），
        // 不遍历则表 u 完全不可见
        for row in &stmt.values {
            for value in row {
                self.visit_expr(value, &table);
            }
        }
    }

    /// 访问 UPDATE 语句
    pub fn visit_update(&mut self, stmt: &UpdateStatement) {
        let table = full_name(&stmt.schema, &stmt.table);
        self.tables.insert(table.clone());
        for (col, val) in &stmt.sets {
            self.add_column(&table, col);
            self.visit_expr(val, &table);
        }
        if let Some(ref where_clause) = stmt.where_clause {
            self.visit_expr(where_clause, &table);
        }
    }

    /// 访问 DELETE 语句
    pub fn visit_delete(&mut self, stmt: &DeleteStatement) {
        let table = full_name(&stmt.schema, &stmt.table);
        self.tables.insert(table.clone());
        if let Some(ref where_clause) = stmt.where_clause {
            self.visit_expr(where_clause, &table);
        }
    }

    /// 访问任意语句
    pub fn visit_statement(&mut self, stmt: &SQLStatement) {
        match stmt {
            SQLStatement::Select(s) => self.visit_select(s),
            SQLStatement::Insert(s) => self.visit_insert(s),
            SQLStatement::Update(s) => self.visit_update(s),
            SQLStatement::Delete(s) => self.visit_delete(s),
            SQLStatement::CreateTable(s) => {
                let table = full_name(&s.schema, &s.table);
                self.tables.insert(table.clone());
                for col in &s.columns {
                    self.add_column(&table, &col.name);
                }
            }
            SQLStatement::DropObject(s) => {
                self.tables.insert(full_name(&s.schema, &s.name));
            }
        }
    }

    fn visit_table_ref(&mut self, tr: &TableReference) {
        match tr {
            TableReference::Table { name, schema, .. } => {
                self.tables.insert(full_name(schema, name));
            }
            TableReference::SubQuery(stmt, _alias) => {
                self.visit_statement(stmt);
            }
            TableReference::Join(_) => {}
        }
    }

    fn visit_select_item(&mut self, item: &SelectItem) {
        match item {
            SelectItem::Expr(expr, _) => {
                self.visit_expr(expr, "");
            }
            SelectItem::Wildcard(_) => {}
        }
    }

    fn visit_expr(&mut self, expr: &SQLExpr, table: &str) {
        match expr {
            SQLExpr::Identifier(parts) => {
                if parts.len() == 2 {
                    self.add_column(&parts[0], &parts[1]);
                } else if parts.len() == 1 && !table.is_empty() {
                    self.add_column(table, &parts[0]);
                }
            }
            SQLExpr::BinaryOp { left, right, .. } => {
                self.visit_expr(left, table);
                self.visit_expr(right, table);
            }
            SQLExpr::Function { args, .. } => {
                for arg in args {
                    self.visit_expr(arg, table);
                }
            }
            SQLExpr::InList { expr, list, .. } => {
                self.visit_expr(expr, table);
                for item in list {
                    self.visit_expr(item, table);
                }
            }
            SQLExpr::Nested(inner) => {
                self.visit_expr(inner, table);
            }
            SQLExpr::Case {
                whens, else_expr, ..
            } => {
                for (cond, result) in whens {
                    self.visit_expr(cond, table);
                    self.visit_expr(result, table);
                }
                if let Some(e) = else_expr {
                    self.visit_expr(e, table);
                }
            }
            SQLExpr::Aggregate { expr: inner, .. } => {
                self.visit_expr(inner, table);
            }
            SQLExpr::SubQuery(stmt) => {
                self.visit_statement(stmt);
            }
            SQLExpr::Exists(stmt, _) => {
                self.visit_statement(stmt);
            }
            SQLExpr::Like { expr, pattern, .. } => {
                self.visit_expr(expr, table);
                self.visit_expr(pattern, table);
            }
            SQLExpr::Between {
                expr, low, high, ..
            } => {
                self.visit_expr(expr, table);
                self.visit_expr(low, table);
                self.visit_expr(high, table);
            }
            SQLExpr::IsNull { expr, .. } => {
                self.visit_expr(expr, table);
            }
            SQLExpr::UnaryOp { expr, .. } => {
                self.visit_expr(expr, table);
            }
            SQLExpr::InSubQuery { expr, query, .. } => {
                self.visit_expr(expr, table);
                self.visit_statement(query);
            }
            SQLExpr::Cast { expr, .. } => {
                self.visit_expr(expr, table);
            }
            SQLExpr::WindowFunction {
                function,
                partition_by,
                order_by,
            } => {
                self.visit_expr(function, table);
                for p in partition_by {
                    self.visit_expr(p, table);
                }
                for o in order_by {
                    self.visit_expr(&o.expr, table);
                }
            }
            _ => {}
        }
    }

    fn add_column(&mut self, table: &str, column: &str) {
        self.tables.insert(table.to_string());
        self.columns
            .entry(table.to_string())
            .or_default()
            .insert(column.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_sql;

    #[test]
    fn test_schema_visitor_select() {
        let sql = "SELECT u.id, u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id WHERE u.age > 18";
        let stmts = parse_sql(sql).unwrap();
        let mut visitor = SchemaVisitor::new();
        for stmt in &stmts {
            visitor.visit_statement(stmt);
        }
        assert!(visitor.tables.contains("users"));
        assert!(visitor.tables.contains("orders"));
        assert!(visitor.columns.get("u").unwrap().contains("id"));
        assert!(visitor.columns.get("u").unwrap().contains("name"));
        assert!(visitor.columns.get("o").unwrap().contains("total"));
    }

    #[test]
    fn test_schema_visitor_insert() {
        let sql = "INSERT INTO products (name, price) VALUES ('a', 10)";
        let stmts = parse_sql(sql).unwrap();
        let mut visitor = SchemaVisitor::new();
        for stmt in &stmts {
            visitor.visit_statement(stmt);
        }
        assert!(visitor.tables.contains("products"));
        assert!(visitor.columns.get("products").unwrap().contains("name"));
        assert!(visitor.columns.get("products").unwrap().contains("price"));
    }

    fn visit(sql: &str) -> SchemaVisitor {
        let stmts = parse_sql(sql).unwrap();
        let mut v = SchemaVisitor::new();
        for stmt in &stmts {
            v.visit_statement(stmt);
        }
        v
    }

    #[test]
    fn test_visitor_update_delete() {
        let v = visit("UPDATE orders SET total = total + 1 WHERE id = 5; DELETE FROM logs");
        assert!(v.tables.contains("orders"));
        assert!(v.tables.contains("logs"));
        assert!(v.columns.get("orders").unwrap().contains("total"));
        assert!(v.columns.get("orders").unwrap().contains("id"));
        // 单列限定表达式 total + 1 中的 total 归属 orders
        assert!(v.columns.get("orders").unwrap().contains("total"));
    }

    #[test]
    fn test_visitor_create_and_drop() {
        let v = visit("CREATE TABLE t (id INT, name VARCHAR(10)); DROP TABLE old_t");
        assert!(v.tables.contains("t"));
        assert!(v.columns.get("t").unwrap().contains("id"));
        assert!(v.columns.get("t").unwrap().contains("name"));
        assert!(v.tables.contains("old_t"));
    }

    #[test]
    fn test_visitor_subquery_and_exists() {
        let v = visit(
            "SELECT * FROM t WHERE EXISTS (SELECT u.id FROM u WHERE u.tid = t.id) \
             AND x IN (SELECT y.id FROM y)",
        );
        assert!(v.tables.contains("t"));
        assert!(v.tables.contains("u"));
        assert!(v.tables.contains("y"));
        assert!(v.columns.get("u").unwrap().contains("id"));
        assert!(v.columns.get("u").unwrap().contains("tid"));
        assert!(v.columns.get("t").unwrap().contains("id"));
        assert!(v.columns.get("y").unwrap().contains("id"));
    }

    #[test]
    fn test_visitor_qualified_table() {
        let v = visit("SELECT a.id FROM db.users a JOIN db.orders o ON a.id = o.uid");
        assert!(v.tables.contains("db.users"));
        assert!(v.tables.contains("db.orders"));
        // 列按别名归属（现有约定）
        assert!(v.columns.get("a").unwrap().contains("id"));
        assert!(v.columns.get("o").unwrap().contains("uid"));
    }

    #[test]
    fn test_visitor_having_limit_offset() {
        let v = visit(
            "SELECT e.dept, SUM(e.salary) FROM emp e GROUP BY e.dept \
             HAVING SUM(e.salary) > 1000 AND e.dept IN (SELECT d.id FROM dept_t d) \
             ORDER BY e.bonus LIMIT 10 OFFSET 5",
        );
        // HAVING / ORDER BY 里的表和列不能被漏掉
        assert!(v.tables.contains("dept_t"), "{:?}", v.tables);
        assert!(v.columns.get("d").unwrap().contains("id"));
        assert!(v.columns.get("e").unwrap().contains("bonus"));
        assert!(v.columns.get("e").unwrap().contains("salary"));

        // LIMIT / OFFSET 里的表达式同样要访问
        let v = visit("SELECT a FROM t LIMIT (SELECT n FROM lim) OFFSET (SELECT o FROM offs)");
        assert!(v.tables.contains("lim"), "{:?}", v.tables);
        assert!(v.tables.contains("offs"), "{:?}", v.tables);
    }

    #[test]
    fn test_visitor_insert_values_subquery() {
        let v = visit("INSERT INTO t VALUES ((SELECT max(id) FROM u))");
        assert!(v.tables.contains("t"));
        // VALUES 里的子查询表不能被漏掉
        assert!(v.tables.contains("u"), "{:?}", v.tables);
    }

    #[test]
    fn test_visitor_schema_qualified_dml() {
        let v = visit(
            "INSERT INTO db.users (id) VALUES (1); \
             UPDATE db.orders SET total = 1 WHERE id = 2; \
             DELETE FROM db.logs WHERE id = 3; \
             CREATE TABLE db.t (id INT); DROP TABLE db.old_t",
        );
        assert!(v.tables.contains("db.users"), "{:?}", v.tables);
        assert!(v.tables.contains("db.orders"), "{:?}", v.tables);
        assert!(v.tables.contains("db.logs"), "{:?}", v.tables);
        assert!(v.tables.contains("db.t"), "{:?}", v.tables);
        assert!(v.tables.contains("db.old_t"), "{:?}", v.tables);
        assert!(v.columns.get("db.users").unwrap().contains("id"));
        assert!(v.columns.get("db.orders").unwrap().contains("total"));
        assert!(v.columns.get("db.orders").unwrap().contains("id"));
        assert!(v.columns.get("db.t").unwrap().contains("id"));
    }

    #[test]
    fn test_visitor_cte_recursion() {
        let v = visit("WITH x AS (SELECT id FROM src) SELECT id FROM x");
        assert!(v.tables.contains("src"));
        assert!(v.tables.contains("x"));
        // 无表限定的列在 SELECT 列表中被丢弃（visit_expr 空表上下文约定）
        assert!(!v.columns.contains_key("src"));
    }
}
