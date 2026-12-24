//! The loops inside built-ins count to the interrupt poll, the texts built-ins
//! build count to the heap cap, and neither changes a result.

use quickjs_oxide::engine::api::core::{
    Context, HeapLimits, Runtime, RuntimeError, RuntimeOptions, Value,
};

fn holds(context: &Context, source: &str) {
    assert_eq!(context.eval(source), Ok(Value::Bool(true)), "{source}");
}

/// Each built-in walks the 5,000 entries made before the interrupt was asked
/// for (a search, which counts 64 of them to a step, more), with no loop or
/// call in JavaScript of its own.
#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes lists of thousands slow"
)]
fn a_built_in_that_walks_a_list_stops_at_an_interrupt() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            "var list = Array.from({ length: 5000 }, (_, i) => i);
             var long = new Array(200000).fill(0);
             var set = new Set(list);
             var typed = Float64Array.from(list);
             var object = Object.fromEntries(list.map((i) => ['k' + i, i]));
             var text = list.join();",
        )
        .unwrap();
    for source in [
        "long.indexOf(-1)",
        "long.lastIndexOf(-1)",
        "long.includes(-1)",
        "list.join()",
        "list.concat(list)",
        "list.toReversed()",
        "list.toSorted()",
        "Array.from(list)",
        "new Set(list)",
        "set.union(set)",
        "list.map(Math.abs)",
        "typed.toSorted()",
        "Object.entries(object)",
        "Object.getOwnPropertyDescriptors(object)",
        "Object.getOwnPropertyNames(object)",
        "Object.assign({}, object)",
        "JSON.stringify(list)",
        "JSON.stringify(object)",
        "JSON.stringify([list], null, 2)",
        "JSON.parse('[' + text + ']')",
        "text.split(',')",
        "text.replaceAll(',', ';')",
    ] {
        runtime.interrupt_handle().interrupt();
        let stopped = context.eval(&format!("try {{ {source} }} catch (e) {{ 'caught' }}"));
        assert_eq!(stopped, Err(RuntimeError::Interrupted), "{source}");
        runtime.interrupt_handle().clear();
        assert!(context.eval(source).is_ok(), "{source}");
    }
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes texts of megabytes slow"
)]
fn a_text_counts_to_the_heap_cap_while_a_built_in_builds_it() {
    let runtime = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits { max_bytes: 8 << 20 },
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    context
        .eval("var part = 'x'.repeat(1 << 20); var fits = Array(3).fill(part); var over = Array(9).fill(part);")
        .unwrap();
    for (fits, over) in [
        ("JSON.stringify(fits)", "JSON.stringify(over)"),
        ("fits.join()", "over.join()"),
        ("part.repeat(3)", "part.repeat(9)"),
        ("part.padEnd(3 << 20)", "part.padEnd(9 << 20)"),
        ("String.raw({ raw: fits })", "String.raw({ raw: over })"),
        (
            "'1,2,3'.replace(/\\d/g, () => part)",
            "'1,2,3,4,5,6,7,8,9'.replace(/\\d/g, () => part)",
        ),
        (
            "'1,2,3'.replaceAll(',', part)",
            "'1,2,3,4,5,6,7,8,9,10'.replaceAll(',', part)",
        ),
    ] {
        assert!(context.eval(&format!("({fits}).length")).is_ok(), "{fits}");
        assert_eq!(
            context.eval(&format!("({over}).length")),
            Err(RuntimeError::OutOfMemory),
            "{over}"
        );
        // What it built no longer counts.
        assert!(context.eval(&format!("({fits}).length")).is_ok(), "{fits}");
    }
}

#[test]
fn long_texts_are_the_same_as_built_in_one_go() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            r#"
            // Longer than the parts a long string is handled in, with what is
            // escaped, and a surrogate pair at every place of the part's end.
            var plain = 'abcdefg"\\\n'.repeat(5000);
            var wide = [0, 1].map((shift) => 'é'.repeat(shift) + '\u{1F600}'.repeat(20000));
            var lone = 'a\uD800'.repeat(20000);
            "#,
        )
        .unwrap();
    for source in [
        "JSON.parse(JSON.stringify(plain)) === plain",
        "JSON.stringify(plain) === '\"' + 'abcdefg\\\\\"\\\\\\\\\\\\n'.repeat(5000) + '\"'",
        "wide.every((text) => JSON.stringify(text) === '\"' + text + '\"')",
        "JSON.stringify(lone) === '\"' + 'a\\\\ud800'.repeat(20000) + '\"'",
        "JSON.stringify({ b: 1, a: [plain, undefined], c: undefined }, ['a', 'c', 'a']) \
         === '{\"a\":[' + JSON.stringify(plain) + ',null]}'",
        "JSON.stringify([[], {}, [1, { a: 2 }]], null, 1) === \
         '[\\n [],\\n {},\\n [\\n  1,\\n  {\\n   \"a\": 2\\n  }\\n ]\\n]'",
        "[plain, plain].join('é') === plain + 'é' + plain",
        "[1, null, 'é'].toLocaleString() === '1,,é'",
        "new Uint8Array([1, 2]).toLocaleString() === '1,2'",
        "String.raw`a${1}\\n${'é'}` === 'a1\\\\né'",
    ] {
        holds(&context, source);
    }
}

#[test]
fn searches_find_across_the_parts_they_look_in() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            "var needle = 'needle';
             // The needle over the end of the first part and past it.
             var places = [0, 65530, 65531, 65533, 65536, 70000, 140000];
             var hay = (at) => '-'.repeat(at) + needle + '-'.repeat(140010 - at);",
        )
        .unwrap();
    for source in [
        "places.every((at) => hay(at).indexOf(needle) === at)",
        "places.every((at) => hay(at).lastIndexOf(needle) === at)",
        "places.every((at) => hay(at).includes(needle))",
        "places.every((at) => (hay(at) + 'é').indexOf(needle) === at)",
        "places.every((at) => hay(at).indexOf(needle, at + 1) === -1)",
        "places.every((at) => hay(at).split(needle).join('+') === '-'.repeat(at) + '+' + '-'.repeat(140010 - at))",
        "hay(70000).indexOf('é') === -1 && hay(70000).lastIndexOf('é') === -1",
        "'abab'.lastIndexOf('ab', 1) === 0 && 'abab'.lastIndexOf('') === 4 && ''.lastIndexOf('') === 0",
        "'abc'.indexOf('') === 0 && 'abc'.indexOf('', 9) === 3 && ''.indexOf('a') === -1",
    ] {
        holds(&context, source);
    }
}

#[test]
fn split_and_replace_keep_their_pieces() {
    let runtime = Runtime::new();
    let context = runtime.context();
    for source in [
        "JSON.stringify('a,b,,c,'.split(',')) === '[\"a\",\"b\",\"\",\"c\",\"\"]'",
        "JSON.stringify('a,b,c'.split(',', 2)) === '[\"a\",\"b\"]'",
        "JSON.stringify('abc'.split('')) === '[\"a\",\"b\",\"c\"]'",
        "JSON.stringify('abc'.split('', 2)) === '[\"a\",\"b\"]'",
        "''.split('').length === 0 && ''.split(',').length === 1 && ''.split().length === 1",
        "'abc'.split()[0] === 'abc' && 'abc'.split(undefined, 0).length === 0",
        "'abc'.split('abc').length === 2 && 'abc'.split('abcd').length === 1",
        "'x-y-z'.replaceAll('-', \"[$&$$$`$'$1$<n>]\") === \"x[-$xy-z$1$<n>]y[-$x-yz$1$<n>]z\"",
        "'2026-12'.replace(/(\\d+)-(\\d+)/, '$2/$1 $3 $<a>') === '12/2026 $3 $<a>'",
        "'2026-12'.replace(/(?<y>\\d+)-(?<m>\\d+)/, '$<m>/$<y>$<no>$<') === '12/2026$<'",
        "'aXbX'.replace(/x/gi, (m, at) => m + at) === 'aX1bX3'",
        "JSON.stringify('a1b2'.split(/(\\d)/)) === '[\"a\",\"1\",\"b\",\"2\",\"\"]'",
        "encodeURIComponent('é/ ') === '%C3%A9%2F%20' && escape('é☃') === '%E9%u2603'",
    ] {
        holds(&context, source);
    }
}

#[test]
fn long_and_short_texts_and_lists_give_the_same_results() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            r"
            // Past the counts a list is looked at, and in any order.
            var pieces = Array.from({ length: 2100 }, (_, i) => 'p' + i);
            var sizes = [1, 2, 8, 9, 20, 700];
            var above = '\u0301', below = '\u0323', cedilla = '\u0327';
            ",
        )
        .unwrap();
    for source in [
        "pieces.join(', ').split(', ').every((piece, i) => piece === 'p' + i)",
        "pieces.join(', ').split(', ').length === 2100",
        "pieces.join('-').split(/-/).every((piece, i) => piece === 'p' + i)",
        "pieces.join('').split('').join('') === pieces.join('')",
        // Marks go by class, those of one class as they were.
        "'e\\u0301\\u0323'.normalize('NFD') === 'e\\u0323\\u0301'",
        "sizes.every((n) => ('e' + (above + below + cedilla).repeat(n) + 'x').normalize('NFD') \
         === 'e' + cedilla.repeat(n) + below.repeat(n) + above.repeat(n) + 'x')",
        "sizes.every((n) => ('a' + (above + '\\u0300').repeat(n)).normalize('NFD') \
         === 'a' + (above + '\\u0300').repeat(n))",
        "'e\\u0301'.normalize() === 'é' && 'é'.normalize('NFD') === 'e\\u0301'",
        "'\\uFB01'.normalize('NFKC') === 'fi' && 'abc'.normalize() === 'abc'",
        "'é'.localeCompare('e\\u0301') === 0 && 'a'.localeCompare('b') === -1 && 'b'.localeCompare('a') === 1",
        "sizes.every((n) => ('e' + (above + below).repeat(n)).localeCompare('e' + (below + above).repeat(n)) === 0)",
        "sizes.every((n) => 'ß'.repeat(n).toUpperCase() === 'SS'.repeat(n) && 'É'.repeat(n).toLowerCase() === 'é'.repeat(n))",
        "sizes.every((n) => 'x'.anchor('\"'.repeat(n)) === '<a name=\"' + '&quot;'.repeat(n) + '\">x</a>')",
        "sizes.every((n) => RegExp.escape('a-b'.repeat(n)) === '\\\\x61\\\\x2db' + 'a\\\\x2db'.repeat(n - 1))",
        "[3, 17000].every((n) => JSON.stringify({ ['\"'.repeat(n)]: 1 }) === '{\"' + '\\\\\"'.repeat(n) + '\":1}')",
        "new Uint16Array(new Set(pieces.keys())).every((value, i) => value === i)",
        "Uint16Array.from(pieces.keys(), (value) => value + 1).every((value, i) => value === i + 1)",
        "Math.sumPrecise(pieces.keys()) === 2100 * 2099 / 2",
        "Object.groupBy(pieces.keys(), (value) => value % 2 ? 'odd' : 'even').odd.length === 1050",
        "Map.groupBy(pieces.keys(), (value) => value % 3).get(2)[1] === 5",
        "new Uint8Array([1, 2, 3, 4]).copyWithin(1, 0, 2).join() === '1,1,2,4'",
        // Comparisons of equal and of nearly equal long strings.
        "sizes.every((n) => { const a = 'ab'.repeat(n * 100), b = 'ab'.repeat(n * 100); \
         return a === b && a == b && !(a < b) && a < b + 'a' && a !== b.slice(1) + 'c' \
         && [a].indexOf(b) === 0 && [a].includes(b) && [a].lastIndexOf(b) === 0; })",
    ] {
        holds(&context, source);
    }
}

#[test]
fn arrays_find_store_and_fill_elements_and_holes() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            r"
            var many = Array.from({ length: 300 }, (_, i) => i % 100);
            var holes = [1, , 3, undefined, NaN, -0, 'a', , 'b', 'a'];
            var alike = { 0: 'x', 1: 'y', 2: 'x', length: 3 };
            var same = (a, b) => a.length === b.length && a.every((v, i) => Object.is(v, b[i]));
            ",
        )
        .unwrap();
    for source in [
        "many.indexOf(70) === 70 && many.indexOf(70, 71) === 170 && many.indexOf(70, -100) === 270",
        "many.lastIndexOf(70) === 270 && many.lastIndexOf(70, 269) === 170 && many.lastIndexOf(70, -231) === -1",
        "many.lastIndexOf(0) === 200 && many.lastIndexOf(0, 0) === 0 && many.lastIndexOf(0, -301) === -1",
        "many.indexOf(100) === -1 && !many.includes(100) && many.includes(99, 299) && !many.includes(98, 299)",
        "many.indexOf(1, 300) === -1 && many.indexOf(1, -1000) === 1 && [].indexOf(1) === -1",
        "holes.indexOf(undefined) === 3 && holes.lastIndexOf(undefined) === 3 && holes.includes(undefined)",
        "[1, , 3].includes(undefined) && [1, , 3].indexOf(undefined) === -1 && ![1, 3].includes(undefined)",
        "new Array(5).includes(undefined) && !new Array(5).includes(null) && new Array(5).indexOf(undefined) === -1",
        "holes.indexOf(NaN) === -1 && holes.includes(NaN) && holes.indexOf(0) === 5 && holes.includes(0)",
        "holes.indexOf('a') === 6 && holes.lastIndexOf('a') === 9 && holes.indexOf('c') === -1 && holes.indexOf('ab') === -1",
        "[1n, 2n].indexOf(2n) === 1 && [1, 1.5].includes(1.5) && ['1'].indexOf(1) === -1 && [holes].indexOf(holes) === 0",
        "['é', '€', 'é€'].indexOf('é' + '€') === 2 && ['ab'.repeat(90)].indexOf('ab'.repeat(90)) === 0",
        "[].indexOf.call(alike, 'x', 1) === 2 && [].lastIndexOf.call(alike, 'y') === 1 && [].includes.call(alike, 'y')",
        "(() => { const a = [1, 2, 3]; return a.indexOf(3, { valueOf() { a.length = 1; return 0; } }) === -1; })()",
        "same(holes.map((v) => v).flat(), [1, 3, undefined, NaN, -0, 'a', 'b', 'a']) && !(1 in holes.map((v) => v))",
        "same([1, 2, 3, 4].fill(9, 1, 3), [1, 9, 9, 4]) && same(new Array(3).fill(0), [0, 0, 0])",
        "same([1, , 3].fill(7), [7, 7, 7]) && same([1, 2].fill(5, 2), [1, 2]) && same([].fill(1), [])",
        "same(many.filter((v) => v > 97), [98, 99, 98, 99, 98, 99]) && many.map((v) => v + 1)[299] === 100",
        "same(many.concat([1, 2]).slice(298), [98, 99, 1, 2]) && [, 1].concat([, 2]).length === 4 && !(0 in [, 1].concat([]))",
        "same([1, 2, 3, 4, 5].splice(1, 2), [2, 3]) && same(Array.from(new Set([3, 1, 3])), [3, 1])",
        "['b', 'é', 'a', '€', 'ab', 'b'].sort().join() === 'a,ab,b,b,é,€' && [10, 9, 1].sort().join() === '1,10,9'",
    ] {
        holds(&context, source);
    }
}

#[test]
fn texts_are_found_from_both_ends() {
    let runtime = Runtime::new();
    let context = runtime.context();
    for source in [
        "'banana'.indexOf('an') === 1 && 'banana'.indexOf('an', 2) === 3 && 'banana'.indexOf('an', 4) === -1",
        "'banana'.indexOf('a') === 1 && 'banana'.indexOf('a', 5) === 5 && 'banana'.indexOf('a', 6) === -1",
        "'banana'.indexOf('') === 0 && 'banana'.indexOf('', 9) === 6 && ''.indexOf('') === 0 && ''.indexOf('a') === -1",
        "'banana'.lastIndexOf('an') === 3 && 'banana'.lastIndexOf('an', 2) === 1 && 'banana'.lastIndexOf('b') === 0",
        "'banana'.lastIndexOf('') === 6 && 'banana'.lastIndexOf('', 2) === 2 && 'ab'.lastIndexOf('abc') === -1",
        "'a€b€é'.indexOf('€', 2) === 3 && 'a€b€é'.indexOf('é') === 4 && 'abc'.indexOf('€') === -1",
        "'a€b€é'.lastIndexOf('b') === 2 && 'a€b€é'.includes('€é') && !'a€b€é'.includes('€€')",
        "'a,b,,c'.split(',').join('|') === 'a|b||c' && 'a€b'.split('€').join() === 'a,b' && 'aaa'.replaceAll('aa', 'b') === 'ba'",
        "'a' < 'b' && 'a' < 'ab' && !('b' < 'ab') && 'é' < '€' && 'z' < 'é' && 'a' <= 'a' && !('a' > 'a')",
    ] {
        holds(&context, source);
    }
}

#[test]
fn a_big_int_prints_every_digit() {
    let runtime = Runtime::new();
    let context = runtime.context();
    for source in [
        "(0n).toString() === '0' && (-7n).toString() === '-7' && String(10n ** 19n) === '1' + '0'.repeat(19)",
        "String(2n ** 64n) === '18446744073709551616' && String(2n ** 64n - 1n) === '18446744073709551615'",
        "[18, 19, 20, 38, 57, 100].every((n) => String(10n ** BigInt(n)) === '1' + '0'.repeat(n) \
         && String(10n ** BigInt(n) - 1n) === '9'.repeat(n))",
        "Array.from({ length: 35 }, (_, i) => i + 2).every((radix) => { \
         const big = 123456789012345678901234567890n * 7n ** 90n; let value = 0n; \
         for (const digit of big.toString(radix)) value = value * BigInt(radix) + BigInt(parseInt(digit, radix)); \
         return value === big; })",
        "(255n).toString(16) === 'ff' && (3n ** 30n).toString(3) === '1' + '0'.repeat(30)",
    ] {
        holds(&context, source);
    }
}

#[test]
fn a_big_int_becomes_the_nearest_number() {
    let runtime = Runtime::new();
    let context = runtime.context();
    for source in [
        "Number(0n) === 0 && 1 / Number(-0n) === Infinity && Number(1n) === 1 && Number(-7n) === -7",
        "Number(2n ** 64n) === 18446744073709551616 && Number(2n ** 1023n) === 2 ** 1023",
        // Halfway between two numbers: the even one.
        "Number(2n ** 53n + 1n) === 9007199254740992 && Number(2n ** 53n + 3n) === 9007199254740996",
        "Number(-(2n ** 53n + 1n)) === -9007199254740992",
        "Number(2n ** 100n + 2n ** 47n) === 2 ** 100 && Number(2n ** 100n + 2n ** 47n + 1n) > 2 ** 100",
        "Number(2n ** 1024n) === Infinity && Number(-(2n ** 5000n)) === -Infinity",
        "Number(2n ** 1024n - 2n ** 970n) === Infinity \
         && Number(2n ** 1024n - 2n ** 970n - 1n) === Number.MAX_VALUE",
        "Array.from({ length: 700 }, (_, k) => 3n ** BigInt(k) + 1n) \
         .every((big) => Number(big) === Number(big.toString()) && Number(-big) === -Number(big))",
        "typeof new Number(5n) === 'object' && new Number(5n) + 1 === 6",
    ] {
        holds(&context, source);
    }
}

#[test]
fn large_big_ints_divide_print_and_compare() {
    let runtime = Runtime::new();
    let context = runtime.context();
    context
        .eval(
            "var big = 3n ** 2000n + 12345n;
             var sizes = [1n, 63n, 64n, 65n, 127n, 128n, 129n, 1000n, 3000n];
             var values = sizes.flatMap((n) => [(1n << n) - 1n, 1n << n, (1n << n) + 1n]);",
        )
        .unwrap();
    for source in [
        "values.every((a) => values.every((b) => \
         [a, -a].every((x) => [b, -b].every((y) => {
             const q = x / y, r = x % y;
             const size = (n) => n < 0n ? -n : n;
             return q * y + r === x && size(r) < size(y) && (r === 0n || r < 0n === x < 0n);
         }))))",
        "[2, 3, 7, 8, 10, 16, 32, 36].every((radix) => {
             const digits = big.toString(radix);
             let read = 0n;
             for (const digit of digits) read = read * BigInt(radix) + BigInt(parseInt(digit, radix));
             return read === big && (-big).toString(radix) === '-' + digits;
         })",
        "BigInt(big.toString()) === big && BigInt('0x' + big.toString(16)) === big \
         && BigInt('0b' + big.toString(2)) === big",
        "BigInt('-000123') === -123n && BigInt('') === 0n && BigInt(' 7 ') === 7n",
        "big == big.toString() && big < (big + 1n).toString() && (big - 1n).toString() < big",
        "1n == '0001' && !(1n == '1x') && !(1n < '1x') && 5n > '-7' && -5n < '7'",
        // More digits than any BigInt has.
        "1n < '9'.repeat(400000) && -1n > '-' + '9'.repeat(400000) && 2n > '0'.repeat(400000) + '1'",
    ] {
        holds(&context, source);
    }
}
