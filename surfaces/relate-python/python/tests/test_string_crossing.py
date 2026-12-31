"""Strings the caller hands the driver that no engine string can hold.

A lone surrogate has no UTF-8 spelling, and a NUL must not truncate what the
engine reads: every crossing refuses the first with ``UnicodeEncodeError`` and
the second with a typed ``relate.Error``, never by running a rewritten or cut
statement. A valid pair and a NUL inside a parameter value cross whole.
"""

import pytest

import relate

LONE_SURROGATES = ["a\ud800b", "a\udc00b", "\udc00\ud800", "tail\ud83d", "\ude00lead"]


def _still_usable(conn):
    assert conn.execute("RETURN 1 AS n").fetchone()["n"] == 1


@pytest.mark.parametrize("bad", LONE_SURROGATES)
def test_lone_surrogate_statement_text_is_refused(db, bad):
    for verb in (db.execute, db.classify):
        with pytest.raises(UnicodeEncodeError):
            verb("RETURN '" + bad + "' AS s")
    with pytest.raises(UnicodeEncodeError):
        db.execute("CREATE (:File {name: '" + bad + "'})")
    assert db.execute("MATCH (f:File) RETURN count(f) AS n").fetchone()["n"] == 0
    _still_usable(db)


@pytest.mark.parametrize("bad", LONE_SURROGATES)
def test_lone_surrogate_connect_path_and_namespace_are_refused(db, bad):
    with pytest.raises(UnicodeEncodeError):
        relate.connect(bad)
    with pytest.raises(UnicodeEncodeError):
        relate.connect(":memory:", namespace=bad)
    with pytest.raises(UnicodeEncodeError):
        db.set_namespace(bad)
    assert db.namespace == "neo4j"
    _still_usable(db)


def test_nul_in_statement_text_is_refused_not_truncated(db):
    # Cut at the NUL this would be ``RETURN 1 AS a`` and succeed.
    with pytest.raises(relate.Error):
        db.execute("RETURN 1 AS a\x00b")
    with pytest.raises(relate.Error):
        db.execute("CREATE (:File {name: 'x'}) RETURN 1 AS a\x00b")
    assert db.execute("MATCH (f:File) RETURN count(f) AS n").fetchone()["n"] == 0
    _still_usable(db)


def test_nul_in_namespace_is_refused_not_truncated(db):
    # Cut at the NUL this would be ``neo4j``, which exists.
    with pytest.raises(relate.Error):
        relate.connect(":memory:", namespace="neo4j\x00x")
    with pytest.raises(relate.Error):
        db.set_namespace("neo4j\x00x")
    assert db.namespace == "neo4j"
    _still_usable(db)


def test_nul_in_connect_path_is_refused():
    with pytest.raises(relate.Error):
        relate.connect(":memory:\x00x")


def test_nul_inside_a_str_parameter_crosses_whole(db):
    value = "a\x00b"
    got = db.execute("RETURN $p AS p", {"p": value}).fetchone()["p"]
    assert got == value
    assert db.execute("RETURN size($p) AS n", {"p": value}).fetchone()["n"] == 3


def test_valid_surrogate_pair_round_trips_in_a_parameter_and_a_literal(db):
    pair = "a\U0001F600b"
    assert db.execute("RETURN $p AS p", {"p": pair}).fetchone()["p"] == pair
    assert db.execute("RETURN '" + pair + "' AS p").fetchone()["p"] == pair
