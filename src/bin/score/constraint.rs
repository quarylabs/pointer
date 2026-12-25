use pointer::{Conflict, Violation};

/// Match complete diagnostic fields, never arbitrary substrings of SQL data.
/// The supported regex subset is a class and a literal detail between wildcards.
pub(super) fn verified(error: &Violation, expected: &str) -> bool {
    let (class, detail) = error.diagnostic();
    let phrase = if let Some(pattern) = expected.strip_prefix("<REGEX>:") {
        let body = pattern.strip_prefix(".*").unwrap_or(pattern);
        let Some((prefix, rest)) = body.split_once(".*") else {
            return false;
        };
        if prefix.strip_suffix(':').unwrap_or(prefix) != class {
            return false;
        }
        let Some(phrase) = rest.strip_suffix(".*") else {
            return false;
        };
        if matches!(
            error,
            Violation::Duplicate {
                conflict: Conflict::Commit,
                ..
            }
        ) && matches!(phrase, "Failed to commit.*duplicate key" | "duplicate key")
        {
            return true;
        }
        if phrase.contains([
            '*', '+', '?', '[', ']', '(', ')', '{', '}', '|', '^', '$', '\\',
        ]) {
            return false;
        }
        phrase
    } else {
        expected
            .strip_prefix(&format!("{class}: "))
            .unwrap_or(expected)
    };

    if phrase == detail {
        return true;
    }
    match error {
        Violation::NotNull { .. } => phrase == "NOT NULL constraint failed",
        Violation::Duplicate {
            conflict: Conflict::Build,
            ..
        } => phrase == "contains duplicates on indexed column",
        Violation::Duplicate {
            kind,
            conflict: Conflict::Existing,
            ..
        } => {
            let suffix = format!("violates {} constraint", kind.name());
            phrase == suffix
                || phrase == "Duplicate key"
                || detail.strip_suffix('.') == Some(phrase)
                || detail.strip_suffix(&format!(" {suffix}.")) == Some(phrase)
        }
        Violation::Duplicate {
            conflict: Conflict::Batch | Conflict::Commit,
            ..
        } => {
            let duplicate = "PRIMARY KEY or UNIQUE constraint violation: duplicate key";
            phrase == "PRIMARY KEY or UNIQUE constraint violation"
                || phrase == duplicate
                || (phrase.strip_prefix("Failed to commit: ") == Some(duplicate)
                    && detail.starts_with("Failed to commit: "))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{run, verified_error};
    use pointer::Error;

    const SETUP: &str = "statement ok
create table t(a int, b int, c varchar unique, primary key(b,a))

statement ok
insert into t values (1,2,'violates primary key constraint')";

    fn passes(sql: &str, expected: &str) -> bool {
        run(&format!(
            "{SETUP}\n\nstatement error\n{sql}\n----\n{expected}"
        ))
        .2 == "PASS"
    }

    #[test]
    fn existing_key_uses_declared_order_and_cast_values() {
        let sql = "insert into t values ('01',2,null)";
        assert!(passes(
            sql,
            r#"<REGEX>:Constraint Error.*Duplicate key "b: 2, a: 1" violates primary key constraint.*"#
        ));
        for wrong in [
            r#"Constraint Error: Duplicate key "a: 1, b: 2""#,
            r#"Constraint Error: Duplicate key "b: 2, a: 3""#,
            "<REGEX>:Constraint Error.*violates unique constraint.*",
            "<REGEX>:Binder Error.*violates primary key constraint.*",
            "<REGEX>:Constraint Error.*",
            "<REGEX>:.*constraint.*",
            "Constraint Error",
            "NOT NULL constraint failed",
            "Duplicate key\nother error",
            "",
        ] {
            assert!(!passes(sql, wrong), "{wrong}");
        }
        let unique = "insert into t values (3,4,'violates primary key constraint')";
        assert!(passes(unique, "violates unique constraint"));
        assert!(!passes(unique, "violates primary key constraint"));
    }

    #[test]
    fn stored_conflict_takes_priority_only_in_the_same_chunk() {
        let sql = "insert into t values (3,4,null),(3,4,null),(1,2,null)";
        assert!(passes(
            sql,
            r#"Duplicate key "b: 2, a: 1" violates primary key constraint."#
        ));
        assert!(!passes(sql, "PRIMARY KEY or UNIQUE constraint violation"));

        let union =
            "insert into t select 3,4,null union all select 3,4,null union all select 1,2,null";
        assert!(passes(
            union,
            r#"PRIMARY KEY or UNIQUE constraint violation: duplicate key "4, 3""#
        ));
        assert!(!passes(
            union,
            r#"Duplicate key "b: 2, a: 1" violates primary key constraint."#
        ));
    }

    #[test]
    fn check_site_matters() {
        let batch = "insert into t values (3,4,null),(3,4,null)";
        assert!(passes(batch, "PRIMARY KEY or UNIQUE constraint violation"));
        assert!(passes(
            batch,
            "PRIMARY KEY or UNIQUE constraint violation: duplicate key"
        ));
        assert!(!passes(
            batch,
            "Failed to commit: PRIMARY KEY or UNIQUE constraint violation: duplicate key"
        ));
        assert!(!passes(batch, "violates primary key constraint"));
        assert!(!passes(batch, "contains duplicates on indexed column"));
        assert!(passes(
            "update t set b=null",
            "NOT NULL constraint failed: t.b"
        ));
        assert!(!passes(
            "update t set b=null",
            "NOT NULL constraint failed: t.a"
        ));
        let wanted = "NOT NULL constraint failed";
        for sql in [
            "insert into t values (3,4,null)",
            "insert into missing values (null)",
            "insert into t values ('bad',null,null)",
            "insert into t values (null,1,null); select 1",
            "unsupported",
        ] {
            assert!(!passes(sql, wanted), "{sql}");
        }
        assert!(!verified_error(&Error::Other(wanted.into()), wanted));
    }

    #[test]
    fn commit_and_index_build_have_distinct_diagnostics() {
        let input = "statement ok
create table d(i int)

statement ok
insert into d values (1),(1)

statement error
alter table d add primary key(i)
----
<REGEX>:Constraint Error.*contains duplicates on indexed column.*

statement ok
create table u(i int unique)

statement ok writer
begin

statement ok writer
insert into u values (1)

statement ok
insert into u values (1)

statement error writer
commit
----
<REGEX>:.*TransactionContext Error.*Failed to commit.*duplicate key.*

query I
select i from u
----
1";
        assert_eq!(run(input).2, "PASS");
        assert_eq!(
            run(&input.replace("Failed to commit.*duplicate key", "duplicate key")).2,
            "PASS"
        );
        for wrong in [
            input.replace("TransactionContext Error", "Constraint Error"),
            input.replace("Failed to commit.*duplicate key", "Failed to commit"),
            input.replace("contains duplicates on indexed column", "Duplicate key"),
        ] {
            assert_ne!(run(&wrong).2, "PASS");
        }
    }
}
