//! The loops inside built-ins count to the interrupt poll, the texts built-ins
//! build count to the heap cap, and neither changes a result.

use quickjs_oxide::engine::api::core::{
    Context, HeapLimits, Runtime, RuntimeError, RuntimeOptions, Value,
};

fn holds(context: &Context, source: &str) {
    assert_eq!(context.eval(source), Ok(Value::Bool(true)), "{source}");
}

/// Each built-in walks the 5,000 entries made before the interrupt was asked
/// for, with no loop or call in JavaScript of its own.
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
             var set = new Set(list);
             var typed = Float64Array.from(list);
             var object = Object.fromEntries(list.map((i) => ['k' + i, i]));
             var text = list.join();",
        )
        .unwrap();
    for source in [
        "list.indexOf(-1)",
        "list.includes(-1)",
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
