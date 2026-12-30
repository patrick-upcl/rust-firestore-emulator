//! One condition per documented fact. "(example)" marks an example taken from the documentation.

use googletest::prelude::*;
use rstest::rstest;

use super::outcome_of;

fn check(condition: &str, expected: &str) {
    expect_that!(outcome_of(condition), eq(expected), "{condition}");
}

// https://firebase.google.com/docs/reference/rules/rules.String
#[googletest::gtest]
#[rstest]
#[case::concatenation("'username' + '@domain.com' == 'username@domain.com'")]
#[case::order("'a' < 'b' && 'b' >= 'b' && 'Z' < 'a'")]
#[case::index("'abc'[0] == 'a'")]
#[case::range("'abcd'[0:3] == 'abc'")]
#[case::empty_range("'abc'[1:1] == ''")]
#[case::string_of_bool("string(true) == 'true'")]
#[case::string_of_int("string(1) == '1'")]
#[case::string_of_float("string(2.0) == '2.0'")]
#[case::string_of_null("string(null) == 'null'")]
#[case::lower("'ABC123'.lower() == 'abc123'")]
#[case::upper("'abc123'.upper() == 'ABC123'")]
#[case::matches("'user@domain.com'.matches('.*@domain[.]com') == true")]
#[case::matches_not("'banana'.matches('.*@domain[.]com') == false")]
#[case::matches_whole_string("'xabcx'.matches('abc') == false")]
#[case::matches_alternatives_whole("'abc'.matches('a|bc') == false")]
#[case::replace("'banana'.replace('a', 'o') == 'bonono'")]
#[case::replace_in_order("'banana'.replace('ana', 'ee') == 'beena'")]
#[case::replace_is_regex("'foo@test.com'.replace('.', '-') == '------------'")]
#[case::replace_is_literal("'a'.replace('(a)', '$1') == '$1'")]
#[case::size("'abc'.size() == 3")]
#[case::size_in_characters("'€😀'.size() == 2")]
#[case::split("'a/b/c'.split('/') == ['a', 'b', 'c']")]
#[case::to_utf8("'**'.toUtf8() == b'\\x2A\\x2A'")]
#[case::to_utf8_multibyte("'€'.toUtf8() == b'\\xE2\\x82\\xAC'")]
#[case::trim("' a '.trim() == 'a' && 'b'.trim() == 'b'")]
#[case::escapes("'\\'\\\\\\u0041\\x42\\103' == \"'\\\\ABC\"")]
fn strings(#[case] condition: &str) {
    check(condition, "true");
}

// https://firebase.google.com/docs/reference/security/storage: "The index and range operators will
// yield an error if the indices provided exceed the string bounds."
#[googletest::gtest]
#[rstest]
#[case::index("'abc'[3] == ''")]
#[case::negative_index("'abc'[-1] == 'c'")]
#[case::range("'abc'[1:4] == 'bc'")]
#[case::reversed_range("'abc'[2:1] == ''")]
#[case::mixed_types("'a' + 1 == 'a1'")]
#[case::mixed_order("'a' < 1")]
#[case::string_of_list("string([]) == '[]'")]
#[case::dynamic_invalid_pattern("'a'.matches('*' + 'a')")]
#[case::split_nothing("'abc'.split('') == []")]
fn string_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/rules/rules.Integer and rules.Float
#[googletest::gtest]
#[rstest]
#[case::precedence("1 + 2 * 3 == 7 && (1 + 2) * 3 == 9")]
#[case::division("5 / 2 == 2 && -5 / 2 == -2")]
#[case::division_without_spaces("5/2 == 2")]
#[case::remainder("5 % 3 == 2")]
#[case::coercion("1 == 1.0 && 1 + 0.5 == 1.5 && 1 < 1.5")]
#[case::int_of_string("int('2') == 2")]
#[case::int_of_float("int(2.0) == 2")]
#[case::float_of_string("float('2.2') == 2.2")]
#[case::float_of_int("float(2) == 2.0")]
#[case::negation("-(1) == -1 && - 1 == -1")]
#[case::smallest("-9223372036854775808 < 0")]
#[case::float_division_by_zero("math.isInfinite(1.0 / 0.0)")]
#[case::nan("math.isNaN(0.0 / 0.0) && 0.0 / 0.0 != 0.0 / 0.0")]
#[case::nan_order("!(0.0 / 0.0 < 1.0) && !(0.0 / 0.0 >= 1.0)")]
#[case::exponent("1.5e3 == 1500")]
fn numbers(#[case] condition: &str) {
    check(condition, "true");
}

#[googletest::gtest]
#[rstest]
#[case::division_by_zero("1 / 0 == 1")]
#[case::remainder_by_zero("1 % 0 == 1")]
#[case::overflow("9223372036854775807 + 1 < 0")]
#[case::negation_overflow("-(-9223372036854775808) < 0")]
#[case::division_overflow("-9223372036854775808 / -1 < 0")]
#[case::int_of_text("int('x') == 1")]
#[case::float_of_text("float('nan') == 1.0")]
#[case::int_of_huge("int(1e30) == 1")]
#[case::negate_text("-('a') == 1")]
fn number_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/security/storage#error_evaluation
#[googletest::gtest]
#[rstest]
#[case("1 / 0 == 1 && true", "error")]
#[case("1 / 0 == 1 && false", "false")]
#[case("1 / 0 == 1 || true", "true")]
#[case("1 / 0 == 1 || false", "error")]
#[case("true && 1 / 0 == 1", "error")]
#[case("false && 1 / 0 == 1", "false")]
#[case("true || 1 / 0 == 1", "true")]
#[case("false || 1 / 0 == 1", "error")]
#[case("!(1 / 0 == 1)", "error")]
#[case("!(1 / 0 == 1 && false)", "true")]
#[case("1 && true", "error")]
#[case("'true'", "error")]
#[case("null", "error")]
#[case("null || true", "true")]
#[case("true ? true : 1 / 0 == 1", "true")]
#[case("1 / 0 == 1 ? true : true", "error")]
#[case("false ? false : false ? false : true", "true")]
#[case("true || false && false", "true")]
fn boolean_operators_absorb_errors(#[case] condition: &str, #[case] expected: &str) {
    check(condition, expected);
}

// https://firebase.google.com/docs/reference/rules/rules.List
#[googletest::gtest]
#[rstest]
#[case::in_list("'a' in ['a','b'] == true || 'a' in ['a','b']")]
#[case::index("['a','b'][1] == 'b'")]
#[case::range("[1,2,3][0:2] == [1,2]")]
#[case::concat("[1].concat([2]) == [1,2]")]
#[case::has_all("['a','b'].hasAll(['a']) && !['a','b'].hasAll(['a','c'])")]
#[case::has_any("['a','b'].hasAny(['c','a']) && !['a'].hasAny([])")]
#[case::has_only_1("['a', 'b'].hasOnly(['a', 'c']) == false")]
#[case::has_only_2("['a', 'b'].hasOnly(['a', 'b', 'c']) == true")]
#[case::has_only_3("['a', 'b'].hasOnly(['b', 'a']) == true")]
#[case::has_only_4("['a', 'a', 'b'].hasOnly(['a', 'b', 'b']) == true")]
#[case::has_only_5("['a', 'a', 'b'].hasOnly(['a', 'b', 'b', 'c']) == true")]
#[case::has_only_empty("[].hasOnly(['a']) && !['a'].hasOnly([])")]
#[case::join("['a', 'b'].join('-') == 'a-b' && [].join('-') == ''")]
#[case::remove_all("['a','b','a'].removeAll(['a']) == ['b']")]
#[case::size("[1,[2,3]].size() == 2")]
#[case::to_set("['a','b','a'].toSet().size() == 2")]
#[case::order_matters("[1,2] != [2,1]")]
// https://firebase.google.com/docs/reference/rules/rules.Set
#[case::set_size("['a','b'].toSet().size() == 2")]
#[case::set_in("'a' in ['a','b'].toSet()")]
#[case::set_equality("['a','b'].toSet() == ['b','a','a'].toSet()")]
#[case::set_is_not_list("['a'].toSet() != ['a']")]
#[case::difference("['a','b'].toSet().difference(['a','c'].toSet()) == ['b'].toSet()")]
#[case::set_has_all_1("['a','b'].toSet().hasAll(['a','c']) == false")]
#[case::set_has_all_2("['d','e','f'].toSet().hasAll(['d','e']) == true")]
#[case::set_has_any_1("['a','b'].toSet().hasAny(['c','d'].toSet()) == false")]
#[case::set_has_any_2("['a','b'].toSet().hasAny(['a','c'].toSet()) == true")]
#[case::set_has_only_1("['a','b'].toSet().hasOnly(['a','c']) == false")]
#[case::set_has_only_2("['a','b'].toSet().hasOnly(['a','b']) == true")]
#[case::intersection("['a','b'].toSet().intersection(['a','c'].toSet()) == ['a'].toSet()")]
#[case::union("['a','b'].toSet().union(['a','c'].toSet()) == ['a', 'b', 'c'].toSet()")]
fn lists_and_sets(#[case] condition: &str) {
    check(condition, "true");
}

#[googletest::gtest]
#[rstest]
#[case::index("['a'][1] == 'a'")]
#[case::range("[1][0:2] == [1]")]
#[case::in_null("'a' in null")]
#[case::in_string("'a' in 'abc'")]
#[case::has_any_of_text("['a'].hasAny('a')")]
#[case::has_any_on_null("resource.hasAny(['a'])")]
#[case::join_lists("[[]].join('') == ''")]
fn list_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/rules/rules.Map
#[googletest::gtest]
#[rstest]
#[case::property("{'a': 1}.a == 1 && {'a': 1}['a'] == 1")]
#[case::keyword_property("{'in': {'match': 1}}.in.match == 1")]
#[case::in_map("'a' in {'a': 1} && !('b' in {'a': 1})")]
#[case::equality("{'a': 1, 'b': [2]} == {'b': [2], 'a': 1} && {'a': 1} != {'a': 1, 'b': 1}")]
#[case::get_default("{'a': 3, 'b': 2}.get('c', 7) == 7")]
#[case::get_default_list("{'a': [2, 7], 'b': [9, 12]}.get('c', [1, 1]) == [1, 1]")]
#[case::get_found("{'a': [2, 7],'b': [9, 12]}.get('b', [1, 1]) == [9, 12]")]
#[case::get_nested("{'a': {'b': 1},'c': 2}.get(['a', 'b'], 7) == 1")]
#[case::get_nested_default("{'a': 1}.get(['a', 'b'], 7) == 7")]
#[case::keys("{'b': 1, 'a': 2}.keys().hasOnly(['a', 'b']) && {'a': 1}.keys() is list")]
#[case::values("{'a': 1}.values() == [1]")]
#[case::size("{}.size() == 0 && {'a': 1}.size() == 1")]
// https://firebase.google.com/docs/reference/rules/rules.MapDiff
#[case::added("{'a':1}.diff({}).addedKeys() == ['a'].toSet()")]
#[case::affected(
    "({'a':0, 'c':0, 'u':0}).diff({'r':0, 'c':1, 'u': 0}).affectedKeys() == ['a', 'r', \
     'c'].toSet()"
)]
#[case::changed("{'a':0}.diff({'a':1, 'b':4}).changedKeys() == ['a'].toSet()")]
#[case::removed("{}.diff({'a':1}).removedKeys() == ['a'].toSet()")]
#[case::unchanged("{'a': 0}.diff({'a':0}).unchangedKeys() == ['a'].toSet()")]
#[case::affected_is_set("{'a': 0}.diff({}).affectedKeys() is set")]
fn maps(#[case] condition: &str) {
    check(condition, "true");
}

// https://firebase.google.com/docs/reference/security/storage: "If a key is not present, an error
// will be returned."
#[googletest::gtest]
#[rstest]
#[case::property("{'a': 1}.b == null")]
#[case::index("{'a': 1}['b'] != 1")]
#[case::of_null("request.auth.uid == null")]
#[case::of_null_negated("request.auth.uid != 'x'")]
#[case::duplicate_key("{'a': 1, 'a': 1}.a == 1")]
#[case::number_as_key("{1: 1}.size() == 1")]
#[case::diff_with_null("{}.diff(null).affectedKeys().size() == 0")]
fn map_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/rules/rules.Path
#[googletest::gtest]
#[rstest]
#[case::from_string("path('path/to/resource') == /path/to/resource")]
#[case::index("/path/to/resource[1] == 'to'")]
#[case::segment("/a/$('b' + 'c')/d == /a/bc/d")]
#[case::bind(
    "(/path/$(foo)/$(bar)).bind({'foo': 'something', 'bar': 'another'}) == /path/something/another"
)]
#[case::binding("(/path/$(foo)).bind({'foo': 'x'}).foo == 'x'")]
#[case::binding_index("(/path/$(foo)).bind({'foo': 'x'})['foo'] == 'x'")]
#[case::request_path("request.path == /databases/(default)/documents/t/x")]
#[case::captures("database == '(default)' && id == 'x'")]
fn paths(#[case] condition: &str) {
    check(condition, "true");
}

#[googletest::gtest]
#[rstest]
#[case::slash_in_segment("/a/$('b/c') == /a/b/c")]
#[case::empty_segment("/a/$('') == /a")]
#[case::number_segment("/a/$(1) == /a/b")]
#[case::empty_path("path('') == /a")]
#[case::index("/a[1] == 'b'")]
#[case::missing_binding("(/a/$(foo)).bind({}) == /a/b")]
fn path_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/rules/rules.Timestamp, rules.timestamp,
// rules.Duration and rules.duration
#[googletest::gtest]
#[rstest]
#[case::request_time("request.time > timestamp.date(2026, 1, 2)")]
#[case::date("request.time.date() == timestamp.date(2026, 1, 2)")]
#[case::parts(
    "request.time.year() == 2026 && request.time.month() == 1 && request.time.day() == 2"
)]
#[case::time_parts(
    "request.time.hours() == 3 && request.time.minutes() == 4 && request.time.seconds() == 5 && \
     request.time.nanos() == 6000000"
)]
#[case::time_of_day("request.time.time() == duration.time(3, 4, 5, 6000000)")]
// 1984-01-02 was a Monday.
#[case::day_of_week("timestamp.date(1984, 1, 2).dayOfWeek() == 1")]
#[case::day_of_week_sunday("timestamp.date(1984, 1, 1).dayOfWeek() == 7")]
#[case::day_of_year("timestamp.date(1984, 12, 31).dayOfYear() == 366")]
#[case::to_millis("timestamp.date(1970, 1, 2).toMillis() == 86400000")]
#[case::to_millis_before_epoch("timestamp.value(-1).toMillis() == -1")]
#[case::from_millis("timestamp.value(86400000) == timestamp.date(1970, 1, 2)")]
#[case::add("timestamp.date(2026, 2, 28) + duration.value(1, 'd') == timestamp.date(2026, 3, 1)")]
#[case::subtract(
    "timestamp.date(2026, 3, 1) - timestamp.date(2026, 2, 28) == duration.value(24, 'h')"
)]
#[case::abs("duration.abs(duration.value(-10, 's')) == duration.value(10, 's')")]
#[case::units(
    "duration.value(1, 'w') == duration.value(7, 'd') && duration.value(1, 'h') == \
     duration.value(60, 'm') && duration.value(1, 's') == duration.value(1000, 'ms') && \
     duration.value(1, 'ms') == duration.value(1000000, 'ns')"
)]
#[case::negative_parts(
    "duration.value(-1500, 'ms').seconds() == -1 && duration.value(-1500, 'ms').nanos() == \
     -500000000"
)]
#[case::duration_order("duration.value(1, 'd') < duration.value(1, 'w')")]
fn times(#[case] condition: &str) {
    check(condition, "true");
}

#[googletest::gtest]
#[rstest]
// "Error, no unit 'y' exists": https://firebase.google.com/docs/reference/security/storage
#[case::unknown_unit("duration.value(1, 'y') < duration.value(1, 'w')")]
#[case::duration_range("duration.value(9223372036854775807, 'w') < duration.value(1, 's')")]
#[case::invalid_date("timestamp.date(2026, 2, 29) < request.time")]
#[case::timestamp_range("timestamp.value(9223372036854775807) > request.time")]
#[case::sum_range("timestamp.date(9999, 12, 31) + duration.value(1, 'w') > request.time")]
#[case::with_number("request.time > 0")]
fn time_errors(#[case] condition: &str) {
    check(condition, "error");
}

// https://firebase.google.com/docs/reference/rules/rules.Bytes, rules.LatLng and rules.math
#[googletest::gtest]
#[rstest]
#[case::hex_and_octal("b'*' == b'\\x2A' && b'*' == b'\\052'")]
#[case::utf8("b'€' == b'\\342\\202\\254'")]
#[case::size("b'\\xFF\\xFF'.size() == 2 && b'€'.size() == 3")]
#[case::base64("b'\\xFB\\xEF\\xBE'.toBase64() == '----'")]
#[case::hex("b'\\x2A'.toHexString() == '2A' && b'€'.toHexString() == 'E282AC'")]
#[case::latlng("latlng.value(45.0, 90.0).latitude() == 45.0")]
#[case::latlng_equality("latlng.value(45, 90) == latlng.value(45.0, 90.0)")]
// One degree of latitude is about 111.2 km.
#[case::distance(
    "latlng.value(0, 0).distance(latlng.value(1, 0)) > 111000.0 && latlng.value(0, \
     0).distance(latlng.value(1, 0)) < 111400.0"
)]
#[case::abs("math.abs(-1) == 1 && math.abs(-1.5) == 1.5")]
#[case::ceil("math.ceil(2.0) == 2 && math.ceil(2.1) == 3 && math.ceil(2.7) == 3")]
#[case::floor("math.floor(1.9) == 1 && math.floor(2.0) == 2 && math.floor(2.7) == 2")]
#[case::round("math.round(1.9) == 2 && math.round(2.4) == 2 && math.round(2.5) == 3")]
#[case::rounding_gives_int("math.floor(1.9) is int")]
#[case::pow("math.pow(2, 2) == 4 && math.pow(1.5, 2) == 2.25 && math.pow(4, 0.5) == 2")]
#[case::sqrt("math.sqrt(4) == 2.0 && math.sqrt(2.25) == 1.5")]
#[case::infinite("math.isInfinite(100) == false && math.isNaN(100) == false")]
// https://firebase.google.com/docs/reference/rules/rules.debug
#[case::debug("debug(debug(1) == debug(1))")]
fn other_types(#[case] condition: &str) {
    check(condition, "true");
}

#[googletest::gtest]
#[rstest]
#[case("true", "bool")]
#[case("b'a'", "bytes")]
#[case("duration.value(1, 's')", "duration")]
#[case("1.0", "float")]
#[case("1.0", "number")]
#[case("1", "int")]
#[case("1", "number")]
#[case("latlng.value(1, 1)", "latlng")]
#[case("[]", "list")]
#[case("{}", "map")]
#[case("/a", "path")]
#[case("[].toSet()", "set")]
#[case("'a'", "string")]
#[case("request.time", "timestamp")]
fn is_operator(#[case] value: &str, #[case] type_name: &str) {
    check(&format!("{value} is {type_name}"), "true");
    check(&format!("null is {type_name}"), "false");
    let other = if type_name == "string" {
        "int"
    } else {
        "string"
    };
    check(&format!("{value} is {other}"), "false");
}

/// Values of different types are unequal, without an error.
#[googletest::gtest]
#[rstest]
#[case("1 == '1'")]
#[case("null == false")]
#[case("[] == {}")]
#[case("request.auth == {}")]
fn different_types_are_not_equal(#[case] condition: &str) {
    check(condition, "false");
}
