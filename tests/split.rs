use pointer::Session;

fn rows(sql: &str) -> Vec<String> {
    Session::default()
        .execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn literal_fields_and_empty_delimiters() {
    assert_eq!(
        rows(
            "select string_split('..a....b..','..'), str_split('a🦆猫b','🦆猫'),
              split('',''), string_to_array('',','), len(split('é🦆',''))"
        ),
        ["['', a, '', b, '']|[a, b]|[]|['']|3"]
    );
    assert_eq!(
        rows(
            "select typeof(split(null,null)), split(null,','), split('ab',null),
              regexp_split_to_array('',null), string_split_regex(null,'x')"
        ),
        ["VARCHAR[]|NULL|[ab]|['']|NULL"]
    );
}

#[test]
fn regex_fields_and_zero_width_progress() {
    assert_eq!(
        rows(
            r"select str_split_regex('a12b3','[0-9]+'), string_split_regex('a.Xb','.x','il'),
              regexp_split_to_array('',''), regexp_split_to_array('',','), regexp_split_to_array('🦆猫','')"
        ),
        ["[a, b, '']|[a, b]|[]|['']|[🦆, 猫]"]
    );
    assert_eq!(
        rows(
            "select str_split_regex('🦆猫b','^'), str_split_regex('ab','$'),
              str_split_regex('abc','(|abc)'), str_split_regex('abc','(abc|)')"
        ),
        ["[🦆, 猫b]|[ab, '']|[a, b, c]|['', '']"]
    );
}

#[test]
fn expansion_restarts_per_input_and_zips_with_unnest() {
    assert_eq!(
        rows(
            "select regexp_split_to_table(s,p) as part,id+1 from
              (values ('axbyc','[xy]',0), ('', '', 1), (null,',',2), ('🔥', null,3)) t(s,p,id)"
        ),
        ["a|1", "b|1", "c|1", "🔥|4"]
    );
    assert_eq!(
        rows("select 42, regexp_split_to_table('a,,',','), unnest(split('x:y',':'))"),
        ["42|a|x", "42||y", "42||NULL"]
    );
    assert!(rows("select regexp_split_to_table('', ''), 42").is_empty());
}

#[test]
fn rejects_bad_types_patterns_options_and_excess_fields() {
    for sql in [
        "select split('a')",
        "select split('a',1)",
        "select split(1,',') where false",
        "select str_split_regex(null,'[')",
        "select string_split_regex('a','[')",
        "select regexp_split_to_table('a',p) from (values ('(')) t(p)",
        "select regexp_split_to_array('a','a','g')",
        "select regexp_split_to_table('a','a','i')",
        "select split(repeat('a', 1500000),'')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn invalid_patterns_fail_only_when_evaluated() {
    assert_eq!(
        rows(
            "select case when true then ['ok'] else str_split_regex('x','[') end,
              str_split_regex(null,p) from (values ('[')) t(p)"
        ),
        ["[ok]|NULL"]
    );
    assert!(
        Session::default()
            .execute_one("select str_split_regex('x','[')")
            .is_err()
    );
}

#[test]
fn split_binds_select_aliases_and_uses_re2_escapes() {
    assert_eq!(
        rows(
            r"select 'a.b' as s, row_number() over () as rn qualify len(str_split_regex(s, '\Q.\E')) = 2"
        ),
        ["a.b|1"]
    );
}
