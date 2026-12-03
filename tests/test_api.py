"""API smoke tests: syntax layer, EXT bindings, custom predicates,
interpreter options, transformations (ports of scattered jRegTab unit tests)."""

import pytest

from pyregtab import (
    AnchorAttributeAtPosition,
    AtpMatcher,
    Bindings,
    CellColor,
    DelimitedFieldSplit,
    FontFamily,
    Recordset,
    RtlCompileError,
    RtlCompiler,
    Schema,
    SchemaReordering,
    StringExtractor,
    TableInterpreter,
    TableSyntax,
    WhitespaceNormalization,
    compile as rtl_compile,
)


def make_table(rows):
    t = TableSyntax(len(rows), len(rows[0]))
    for r, row in enumerate(rows):
        for c, v in enumerate(row):
            t.cell(r, c).set_text(v)
    return t


def test_syntax_structure():
    t = TableSyntax(3, 4)
    assert t.num_rows == 3 and t.num_cols == 4
    assert len(t.subtables()) == 1
    t.define_subtables(0, 2)
    assert len(t.subtables()) == 2
    assert t.cell(2, 0).subtable.row_start == 2
    t.define_subrow(0, 0, 1)
    t.define_subrow(0, 2, 3)
    assert len(t.row(0).subrows()) == 2
    assert [c.col for c in t.row(0).subrows()[1].cells()] == [2, 3]
    cell = t.cell(0, 0)
    cell.text = "  hi\nthere"
    assert cell.text_indent == 2 and cell.text_multiline and not cell.text_blank
    cell.font_bold = True
    cell.font_family = FontFamily.MONOSPACED
    cell.bg_color = CellColor(1, 2, 3)
    assert cell.font_bold and cell.font_family == FontFamily.MONOSPACED
    assert cell.bg_color == CellColor(1, 2, 3)


def test_schema_and_recordset():
    s = Schema(["A", "B"])
    with pytest.raises(Exception):
        Schema(["A", "A"])
    rs = Recordset(s, [{"A": "1", "B": "2"}, {"A": "3"}])
    assert len(rs) == 2
    assert rs[0]["A"] == "1"
    assert rs[1]["B"] is None
    assert rs[0].values() == {"A": "1", "B": "2"}


def test_string_extractors():
    assert StringExtractor.trimmed().apply("  x ") == "x"
    assert StringExtractor.whitespace_normalized().apply(" a\t b ") == "a b"
    assert StringExtractor.substring(0, 2).apply("abcdef") == "ab"
    assert StringExtractor.upper_case().apply("ab") == "AB"
    assert StringExtractor.replaced(r"\d+", "#").apply("a1b22") == "a#b#"
    chain = StringExtractor.chain(
        StringExtractor.replaced(",", "."), StringExtractor.trimmed()
    )
    assert chain.apply(" 1,5 ") == "1.5"
    assert StringExtractor.custom("x", lambda s: s[::-1]).apply("abc") == "cba"


def test_ext_bindings():
    table = make_table([["Total", "5"], ["Item", "3"]])
    bindings = Bindings.of().cell("isTotal", lambda c: c.text.startswith("Total"))
    p = RtlCompiler.compile(
        "[ [EXT('isTotal') ? VAL : SR->REC] [VAL] ]\n[ [] [] ]", bindings
    )
    itm = AtpMatcher.match(p, table)
    assert itm is not None
    rs = TableInterpreter().interpret(itm)
    assert len(rs) == 1


def test_ext_unbound_raises():
    with pytest.raises(RtlCompileError):
        RtlCompiler.compile("[ [EXT('nope') ? VAL] ]")


def test_missing_value_handler():
    table = make_table([["a", "b"]])
    p = rtl_compile("[ [VAL : SR{1}->REC] [VAL] ]")
    itm = AtpMatcher.match(p, table)
    rs = (
        TableInterpreter()
        .with_missing_value_handler(lambda attr: f"<{attr}>")
        .interpret(itm)
    )
    assert len(rs) == 1


def test_anonymous_attribute_template():
    table = make_table([["a", "b"]])
    p = rtl_compile("[ [VAL : SR{1}->REC] [VAL] ]")
    itm = AtpMatcher.match(p, table)
    rs = TableInterpreter().with_anonymous_attribute_template("A%i").interpret(itm)
    assert rs.schema.attributes == ["A1", "A2"]


def test_transformations():
    s = Schema(["A", "B"])
    rs = Recordset(s, [{"A": " x  y ", "B": "1/2"}])
    rs2 = WhitespaceNormalization().apply(rs)
    assert rs2[0]["A"] == "x y"
    rs3 = DelimitedFieldSplit("/").apply(rs)
    assert rs3.schema.attributes == ["$a_1", "$a_2", "$a_3"]
    assert [rs3[0][a] for a in rs3.schema.attributes] == [" x  y ", "1", "2"]
    rs4 = SchemaReordering(["B", "A"]).apply(rs)
    assert rs4.schema.attributes == ["B", "A"]
    assert rs4[0]["B"] == "1/2"
    # the anchor attribute moves, its name travels with its values
    rs5 = AnchorAttributeAtPosition(1).apply(rs)
    assert rs5.schema.attributes == ["B", "A"]
    assert rs5[0]["A"] == " x  y " and rs5[0]["B"] == "1/2"


def test_custom_cell_predicate_matching():
    from pyregtab import (
        AtomicContentSpec,
        CellMatchCondition,
        CellPattern,
        CellPredicate,
        Quantifier,
        RowPattern,
        SubtablePattern,
        TablePattern,
    )

    table = make_table([["keep", "drop"]])
    cond = CellMatchCondition(
        CellPredicate.custom("starts with k", lambda c: c.text.startswith("k"))
    )
    p = TablePattern.of(
        SubtablePattern.of(
            RowPattern.of(
                CellPattern.of(cond, Quantifier.one(), AtomicContentSpec.val()),
                CellPattern.skip(),
            )
        )
    )
    itm = AtpMatcher.match(p, table)
    assert itm is not None
    items = itm.semantics.cell_derived_items()
    assert [i.str for i in items] == ["keep"]
    assert items[0].cell.text == "keep"


def test_parallel_matching_releases_gil():
    """Batch scenario (plan §4.5): matching/interpretation of pure-native
    patterns runs correctly from a thread pool (GIL released inside)."""
    from concurrent.futures import ThreadPoolExecutor

    p = rtl_compile("[ [VAL : ST*->REC] [VAL] ]\n[ [] [VAL] ]")

    def work(i):
        t = make_table([[f"a{i}", "b"], ["", f"c{i}"]])
        itm = AtpMatcher.match(p, t)
        rs = TableInterpreter().interpret(itm)
        return rs[0][rs.schema.attributes[0]]

    with ThreadPoolExecutor(max_workers=8) as ex:
        results = list(ex.map(work, range(64)))
    assert results == [f"a{i}" for i in range(64)]


def test_serializer_and_repr():
    p = rtl_compile("[ [VAL : ST*->REC] [VAL] ]")
    from pyregtab import AtpToRtlSerializer

    s = AtpToRtlSerializer.serialize(p)
    assert "REC" in s and s.startswith("[")


def test_match_many():
    """AtpMatcher.match_many (plan §4.5): batch parity with match — results
    arrive in input order, non-matching tables yield None, and matched
    structure is written back to each input table."""
    p = rtl_compile("[ [VAL : ST*->REC] [VAL] ]\n[ [] [VAL] ]")
    tables = [make_table([[f"a{i}", "b"], ["", f"c{i}"]]) for i in range(32)]
    tables.insert(7, make_table([["too small"]]))  # does not match

    itms = AtpMatcher.match_many(p, tables)

    assert len(itms) == 33
    assert itms[7] is None
    for i, itm in enumerate(itms):
        if i == 7:
            continue
        j = i if i < 7 else i - 1
        assert itm is not None
        rs = TableInterpreter().interpret(itm)
        assert rs[0][rs.schema.attributes[0]] == f"a{j}"


def test_match_many_with_python_callbacks():
    """match_many falls back to the sequential GIL path when the pattern
    holds Python callables (EXT bindings) and still returns correct results."""
    bindings = Bindings.of().cell("isX", lambda c: c.text == "x")
    p = RtlCompiler.compile("[ [EXT('isX') ? VAL] ]", bindings)
    itms = AtpMatcher.match_many(p, [make_table([["x"]]), make_table([["y"]])])
    assert itms[0] is not None and itms[1] is None


def test_match_many_empty():
    p = rtl_compile("[ [VAL] ]")
    assert AtpMatcher.match_many(p, []) == []


def test_recordset_to_csv(tmp_path):
    rs = Recordset(
        Schema(["A", "B,x", "C"]),
        [
            {"A": "plain", "B,x": 'say "hi"', "C": None},
            {"A": "multi\nline", "B,x": "", "C": "z"},
        ],
    )
    csv = rs.to_csv()
    assert csv == (
        'A,"B,x",C\r\n'
        'plain,"say ""hi""",\r\n'
        '"multi\nline",,z\r\n'
    )
    # separator and missing-value placeholder
    assert rs.to_csv(sep=";", missing="NULL") == (
        'A;B,x;C\r\n'
        'plain;"say ""hi""";NULL\r\n'
        '"multi\nline";;z\r\n'
    )
    # writing to a file returns None and round-trips byte-for-byte
    out = tmp_path / "rs.csv"
    assert rs.to_csv(out) is None
    assert out.read_bytes().decode("utf-8") == csv


def test_recordset_to_csv_header_modes(tmp_path):
    rs = Recordset(
        Schema(["A", "B"]),
        [{"A": "first\nline", "B": 'say "hi"'}, {"A": None, "B": "x;y"}],
    )
    data = '"first\nline";"say ""hi"""\nNULL;"x;y"\n'
    for header in (True, False):
        expected = ('A;B\n' if header else '') + data
        options = dict(sep=";", missing="NULL", newline="\n", header=header)
        assert rs.to_csv(**options) == expected
        out = tmp_path / "rs.csv"
        assert rs.to_csv(out, **options) is None
        assert out.read_bytes() == expected.encode("utf-8")


def test_empty_recordset_to_csv_header_modes(tmp_path):
    rs = Recordset(Schema(["A", "B"]), [])
    assert rs.to_csv() == "A,B\r\n"
    for header, expected in ((True, "A,B\r\n"), (False, "")):
        assert rs.to_csv(header=header) == expected
        out = tmp_path / "empty.csv"
        out.write_bytes(b"previous contents")
        assert rs.to_csv(out, header=header) is None
        assert out.read_bytes() == expected.encode("utf-8")


def test_interpreter_num_threads_callbacks_and_missing_handler():
    import threading

    callback_threads = []
    handler_threads = []

    def same(_anchor, _candidate):
        callback_threads.append(threading.get_ident())
        return True

    def missing(_attribute):
        handler_threads.append(threading.get_ident())
        return "missing"

    bindings = Bindings.of().filter("same", same)
    rtl = "[ [VAL: 'v1'->AVP, (ROW & EXT('same'))->REC] [VAL: 'v2'->AVP] ]+"
    pattern = RtlCompiler.compile(rtl, bindings)

    def run(threads):
        table = make_table([["a", "1"], ["b", "2"], ["c", "3"]])
        itm = AtpMatcher.match(pattern, table)
        return (
            TableInterpreter()
            .with_num_threads(threads)
            .with_missing_value_handler(missing)
            .interpret(itm)
            .to_csv()
        )

    assert run(1) == run(4)
    assert callback_threads and handler_threads
    assert set(callback_threads) == {threading.get_ident()}
    assert set(handler_threads) == {threading.get_ident()}
    with pytest.raises(ValueError, match="positive"):
        TableInterpreter().with_num_threads(0)


def test_interpreter_num_threads_large_missing_values_match():
    rtl = (
        "[ [VAL: 'key'->AVP, ROW->REC] [VAL: 'a'->AVP] ]+\n"
        "[ [VAL: 'key'->AVP, ROW->REC] [VAL: 'b'->AVP] ]+"
    )
    pattern = RtlCompiler.compile(rtl)
    rows = [[f"key{i}", f"a{i}"] for i in range(35_000)] + [[f"key{i}", f"b{i}"] for i in range(35_000)]

    def run(threads):
        table = make_table(rows)
        itm = AtpMatcher.match(pattern, table)
        rs = (
            TableInterpreter()
            .with_num_threads(threads)
            .with_missing_value_handler(lambda _attr: "missing")
            .interpret(itm)
        )
        return rs.to_csv()

    assert run(1) == run(4)


def test_interpreter_num_threads_concurrent_scoped_pools():
    from concurrent.futures import ThreadPoolExecutor

    pattern = rtl_compile("[ [VAL: 'v'->AVP, ()->REC] ]+")
    rows = [[f"v{i}"] for i in range(70_000)]

    def run(threads):
        table = make_table(rows)
        itm = AtpMatcher.match(pattern, table)
        return TableInterpreter().with_num_threads(threads).interpret(itm).to_csv()

    expected = run(1)
    with ThreadPoolExecutor(max_workers=2) as pool:
        outputs = list(pool.map(run, [2, 2]))
    assert outputs == [expected, expected]



def test_hierarchical_backtracking_boundaries_and_pairs():
    table = make_table([["A"], ["X"]])
    pattern = rtl_compile("{ [ [VAL] ]+ } { [ ['X'? VAL] ] }")
    itm = AtpMatcher.match(pattern, table)
    assert itm is not None
    assert [(s.row_start, s.row_end) for s in table.subtables()] == [(0, 0), (1, 1)]
    assert [(i.cell.row, i.cell.col) for i in itm.semantics.cell_derived_items()] == [(0, 0), (1, 0)]

    table = make_table([["A", "B"]])
    pattern = rtl_compile("[ { [VAL]+ } { ['B'? VAL] } ]")
    itm = AtpMatcher.match(pattern, table)
    assert itm is not None
    assert [(s.col_start, s.col_end) for s in table.row(0).subrows()] == [(0, 0), (1, 1)]
    assert [(i.cell.row, i.cell.col) for i in itm.semantics.cell_derived_items()] == [(0, 0), (0, 1)]


@pytest.mark.parametrize("with_callback", [False, True])
def test_semantic_failure_retries_next_match_through_python(with_callback):
    table = make_table([["left:value", "plain"]])
    first = "EXT('any') ? VAL ':' VAL" if with_callback else "VAL ':' VAL"
    bindings = Bindings.of().cell("any", lambda _cell: True) if with_callback else None
    pattern = RtlCompiler.compile(f"[ {{ [{first}]+ }} {{ [VAL]* }} ]", bindings)

    itm = AtpMatcher.match(pattern, table)

    assert itm is not None
    assert [i.str for i in itm.semantics.cell_derived_items()] == ["left", "value", "plain"]
    assert [(s.col_start, s.col_end) for s in table.row(0).subrows()] == [(0, 0), (1, 1)]


def test_rejecting_all_semantic_matches_does_not_modify_python_syntax():
    table = make_table([["left:value", "plain"]])
    pattern = rtl_compile("[ { [VAL ':' VAL]+ } { [VAL ':' VAL]* } ]")

    assert AtpMatcher.match(pattern, table) is None
    assert [(s.row_start, s.row_end) for s in table.subtables()] == [(0, 0)]
    assert [(s.col_start, s.col_end) for s in table.row(0).subrows()] == [(0, 1)]
