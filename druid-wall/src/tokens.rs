//! 词法/文本级工具：wall 的解析失败兜底与 quick_check 都在这里，统一与 lexer 同源。

use crate::config::DenyOperation;
use druid_sql::token::Token;

/// 用词法 token 重建「字面量之外」的匹配文本——deny_functions / deny_keywords 的唯一输入源。
///
/// ⚠️ quick_check 必须与 lexer 同源，**不得自行实现字符串解析**：字符串（`'..'`、`N'..'`）、
/// 十六进制字面量（`X'..'`）的边界一律由 `druid-sql` 词法器决定，这里只把「数据」token
/// 换成空格，其余 token 原样拼回。历史两次 `deny_keywords` 整体致盲都是因为 checker
/// 自建了引号状态机，被一个奇数引号翻转奇偶后把其后全部文本当字符串跳过：
///   1) Round 2：`\'` 致盲（自建单引号扫描只数奇偶）——修成双模式扫描后，
///   2) Round 3：`"O'Brien"` / `` `a'b` `` 里的奇数个 `'` 再次致盲（扫描器不认 `"` 与反引号），
///      真机实测 `UPDATE t SET name = "O'Brien" WHERE secret = 42` 可执行并改数据。
///
/// 注释 token 保留内容（Display 带内容）——`SELECT 1--<tab>SLEEP(1)` 的 SLEEP 写在注释里，
/// 但 MySQL 会不会执行该注释取决于 `--` 后是否真为空白，故保持拦截。
/// 引号标识符取引号内原文：MySQL/MariaDB 会真正执行 `` `SLEEP`(1) ``，不是数据。
pub(crate) fn bare_text(sql: &str) -> String {
    let mut out = String::new();
    for t in druid_sql::parser::lexer::tokenize(sql) {
        match t {
            // 数据 token：不参与匹配（字符串内的单词不应命中关键字/函数名）
            Token::StringLit(_) | Token::HexString(_) => out.push(' '),
            // `@x` / `@@version` / `@'a b'` 是**变量名**，MySQL 不会把它当代码执行
            // （对比 QuotedIdent：`` `SLEEP`(1) `` 会被真正执行，故那边必须保留原文）。
            // 判据与上方注释同一原则：后端当代码执行 → 保留；当数据 → 丢弃。
            Token::Variable(_) => out.push(' '),
            Token::Eof => {}
            Token::QuotedIdent(s) => {
                out.push_str(&s);
                out.push(' ');
            }
            other => {
                out.push_str(&other.to_string());
                out.push(' ');
            }
        }
    }
    out.to_lowercase()
}

/// sql_mode 分歧闸门：`\` 与 `'` 的组合在两种 sql_mode 下字符串边界不同，
/// 同一段文本对后端的语义因此无法确定，只能 fail-closed。
/// 返回值仅用于内部一致性比较，**不参与任何匹配**（匹配文本来自 `bare_text`）。
///
/// 这里按两种真实存在的行为各扫一遍：
/// - MySQL 默认模式：`\'` 与 `\\` 是转义
/// - `NO_BACKSLASH_ESCAPES` 模式：`\` 是普通字符，字符串在 `\'` 的引号处闭合
///
/// - 两遍结果一致 → 确定，返回该文本
/// - 默认模式闭合、NBE 未闭合 → 用默认模式结果（如 `'it\'s'`，默认模式合法）
/// - 默认模式未闭合、NBE 闭合 → 两种模式对「字符串边界」分歧，而 NBE 模式会
///   把分歧区间当代码执行（如 `'a\', SLEEP(1), 'x'`）→ fail-closed 拒绝
/// - 两遍都未闭合 → 保持既有行为（两端 DB 均报 1064），返回已收集的文本
///
/// ⚠️ 两次扫描不是冗余，**不要合并成一次**：同一段文本在两种 sql_mode 下
/// 字符串边界不同、执行语义也不同（NBE 下分歧区间会被当作代码执行），
/// 只扫一遍就等于让攻击者用一个 `\'` 选用对自己有利的那种解析。
/// 回归测试：`wall_rules.rs::test_sql_mode_divergence_on_escaped_quote_fails_closed`。
///
/// ⚠️ quick_check 必须与 lexer 同源，**不得再在这里（或任何地方）自行实现字符串解析**：
/// 本函数只回答「两种 sql_mode 是否分歧」，字符串/标识符/注释的边界以 `bare_text`
/// 的词法 token 为唯一实现。历史两次绕过（`\'` 与 `"`/反引号）都源于 checker 自建状态机。
pub(crate) fn strip_string_literals(s: &str) -> Result<String, &'static str> {
    let (esc, esc_closed) = scan_outside_strings(s, true);
    let (nbe, nbe_closed) = scan_outside_strings(s, false);
    match (esc_closed, nbe_closed) {
        (true, true) => {
            if esc == nbe {
                Ok(esc)
            } else {
                Err("backslash-quote changes string boundary")
            }
        }
        (true, false) => Ok(esc),
        (false, true) => Err("backslash-quote changes string boundary"),
        (false, false) => Ok(esc),
    }
}

/// 分歧闸门专用扫描：返回（字符串外部文本, 字符串是否全部闭合）。
/// ⚠️ 只给 `strip_string_literals` 判断两种 sql_mode 是否分歧用，产物不做匹配；
/// 任何「哪段是字符串」的判定都必须走 `bare_text` 的词法 token。
/// `backslash_escapes=true` 时 `\'` / `\\` 视为转义（MySQL 默认模式）；
/// `''`（双写引号）在两种模式下都是转义引号。
fn scan_outside_strings(s: &str, backslash_escapes: bool) -> (String, bool) {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            out.push(c);
            continue;
        }
        // 进入字符串，找到闭合引号
        loop {
            match chars.next() {
                None => return (out, false), // 未闭合
                Some('\\') if backslash_escapes => {
                    if chars.next().is_none() {
                        return (out, false); // 字符串以反斜杠结尾
                    }
                }
                Some('\'') => {
                    if chars.peek() == Some(&'\'') {
                        chars.next(); // '' 继续留在字符串内
                    } else {
                        break;
                    }
                }
                Some(_) => {}
            }
        }
    }
    (out, true)
}

/// 事务控制语句安全通道。parser 未建模这些语句，且它们不承载可拒绝语义，
/// 但默认 fail-closed 会把 `BEGIN`/`COMMIT` 一并拒掉 —— 真实应用根本没法开事务。
///
/// 只接受精确的 token 形状（末尾分号除外），避免借控制语句夹带载荷：
/// `BEGIN; DROP TABLE t`、`SAVEPOINT a; DROP TABLE t` 形状不匹配，照常拒绝。
pub(crate) fn is_transaction_control(sql: &str) -> bool {
    let mut words: Vec<String> = Vec::new();
    for t in tokens_without_comments(sql) {
        let w = match t {
            Token::Ident(w) => w.to_ascii_uppercase(),
            Token::QuotedIdent(_) => "\u{ab}ident\u{bb}".to_string(), // 任意引号标识符
            Token::Semicolon => ";".to_string(),
            Token::Begin => "BEGIN".to_string(),
            Token::Commit => "COMMIT".to_string(),
            Token::Rollback => "ROLLBACK".to_string(),
            Token::End => "END".to_string(),
            Token::Start => "START".to_string(),
            Token::Transaction => "TRANSACTION".to_string(),
            Token::With => "WITH".to_string(),
            Token::Eof => continue,
            _ => return false, // 出现其它关键字/运算符/字面量 → 不是纯事务控制语句
        };
        words.push(w);
    }
    while words.last().is_some_and(|w| w == ";") {
        words.pop();
    }
    let w: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
    matches!(
        w.as_slice(),
        ["BEGIN"]
            | ["BEGIN", "WORK"]
            | ["END"]
            | ["COMMIT"]
            | ["COMMIT", "WORK"]
            | ["ROLLBACK"]
            | ["ROLLBACK", "WORK"]
            | ["ROLLBACK", "TO", _]
            | ["ROLLBACK", "TO", "SAVEPOINT", _]
            | ["START", "TRANSACTION"]
            | ["SAVEPOINT", _]
            | ["RELEASE", "SAVEPOINT", _]
    ) || (w.len() >= 2
        && w[0] == "START"
        && w[1] == "TRANSACTION"
        && w[2..].iter().all(|x| {
            matches!(
                *x,
                "READ" | "ONLY" | "WRITE" | "WITH" | "CONSISTENT" | "SNAPSHOT"
            )
        }))
}

/// SQL 词法 token（跳过注释）——空白/注释不影响判定
pub(crate) fn tokens_without_comments(sql: &str) -> impl Iterator<Item = Token> + '_ {
    druid_sql::parser::lexer::tokenize(sql)
        .into_iter()
        .filter(|t| !matches!(t, Token::Comment(_) | Token::BlockComment(_)))
}

/// 去掉 Eof 后的 token 序列（供分类与切分复用）
pub(crate) fn body_tokens(sql: &str) -> Vec<Token> {
    tokens_without_comments(sql)
        .filter(|t| *t != Token::Eof)
        .collect()
}

/// 按顶层分号切分为语句切片（忽略空语句）；用于解析失败时的逐条兜底检查
pub(crate) fn split_statements(toks: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, t) in toks.iter().enumerate() {
        if *t == Token::Semicolon {
            if i > start {
                out.push(&toks[start..i]);
            }
            start = i + 1;
        }
    }
    if start < toks.len() {
        out.push(&toks[start..]);
    }
    out
}

/// 按 token 归类一条语句的 DenyOperation。
/// 先剥离 `EXPLAIN [ANALYZE]` 前缀（与 parser 一致；`EXPLAIN ANALYZE` 会真正执行语句）。
/// `WITH` 不直接当 SELECT：跟踪括号深度，取顶层第一个 DML 关键字
/// （`WITH c AS (...) DELETE ...` → Delete），找不到返回 None。
pub(crate) fn classify_tokens(toks: &[Token]) -> Option<DenyOperation> {
    let toks = match toks.first() {
        Some(Token::Explain) => match toks.get(1) {
            Some(Token::Analyze) => &toks[2..],
            _ => &toks[1..],
        },
        _ => toks,
    };
    let first = toks.first()?;
    Some(match first {
        Token::Select => DenyOperation::Select,
        Token::With => return classify_with(toks),
        Token::Insert | Token::Replace => DenyOperation::Insert,
        Token::Update => DenyOperation::Update,
        Token::Delete => DenyOperation::Delete,
        Token::Truncate => DenyOperation::Truncate,
        Token::Alter => DenyOperation::AlterTable,
        Token::Drop => DenyOperation::DropTable,
        Token::Grant => DenyOperation::Grant,
        Token::Revoke => DenyOperation::Revoke,
        // CREATE [UNIQUE] INDEX 与 CREATE TABLE/VIEW/DATABASE 区分
        Token::Create => {
            let a = toks.get(1);
            let b = toks.get(2);
            if matches!(a, Some(Token::Index)) || matches!(b, Some(Token::Index)) {
                DenyOperation::CreateIndex
            } else {
                DenyOperation::CreateTable
            }
        }
        // CALL/EXECUTE 不是关键字 token，按标识符文本判定
        Token::Ident(w) => match w.to_ascii_uppercase().as_str() {
            "CALL" => DenyOperation::Call,
            "EXECUTE" => DenyOperation::Execute,
            _ => return None,
        },
        _ => return None,
    })
}

fn classify_with(toks: &[Token]) -> Option<DenyOperation> {
    let mut depth = 0usize;
    for t in &toks[1..] {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Select if depth == 0 => return Some(DenyOperation::Select),
            Token::Insert | Token::Replace if depth == 0 => return Some(DenyOperation::Insert),
            Token::Update if depth == 0 => return Some(DenyOperation::Update),
            Token::Delete if depth == 0 => return Some(DenyOperation::Delete),
            _ => {}
        }
    }
    None
}

/// 语句顶层（括号深度 0）是否出现 WHERE（子查询里的 WHERE 不算）
pub(crate) fn has_top_level_where(toks: &[Token]) -> bool {
    let mut depth = 0usize;
    for t in toks {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Where if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// 按 token 序列判定 INTO OUTFILE / INTO DUMPFILE。
/// token 化天然忽略空白与注释：`INTO  OUTFILE`、`INTO/**/OUTFILE`、大小写混写均可命中，
/// 不用子串匹配（子串匹配会被多空格/注释绕过，且漏掉 INTO DUMPFILE）
pub(crate) fn has_into_file_tokens(toks: &[Token]) -> bool {
    let mut iter = toks.iter().peekable();
    while let Some(t) = iter.next() {
        if *t == Token::Into {
            if let Some(Token::Ident(w)) = iter.peek() {
                let w = w.to_ascii_uppercase();
                if w == "OUTFILE" || w == "DUMPFILE" {
                    return true;
                }
            }
        }
    }
    false
}

/// 解析失败兜底：按 token 找表引用里的 `schema.table` 并比中 `deny_schemas`。
/// 覆盖 `FROM/INTO/UPDATE/TABLE/VIEW/INDEX/JOIN/TRUNCATE` 后的限定名
/// （`WITH ... DELETE FROM mysql.user`、`INSERT INTO mysql.user SELECT ...` 等）。
pub(crate) fn denied_schema_tokens<'a>(
    toks: &[Token],
    deny_schemas: &'a [String],
) -> Option<&'a String> {
    if deny_schemas.is_empty() {
        return None;
    }
    for i in 0..toks.len() {
        let kw = matches!(
            toks[i],
            Token::From
                | Token::Into
                | Token::Update
                | Token::Table
                | Token::View
                | Token::Index
                | Token::Join
                | Token::Truncate
        );
        if !kw {
            continue;
        }
        let (Some(Token::Ident(s) | Token::QuotedIdent(s)), Some(Token::Dot)) =
            (toks.get(i + 1), toks.get(i + 2))
        else {
            continue;
        };
        if let Some(hit) = deny_schemas
            .iter()
            .find(|d| d.eq_ignore_ascii_case(s.as_str()))
        {
            return Some(hit);
        }
    }
    None
}

pub(crate) fn has_into_file_clause(sql: &str) -> bool {
    has_into_file_tokens(&body_tokens(sql))
}
