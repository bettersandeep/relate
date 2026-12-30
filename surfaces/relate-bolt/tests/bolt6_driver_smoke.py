#!/usr/bin/env python3
"""Official Neo4j Python driver smoke at Bolt 6.0 (ADR-1018).

The server offers Bolt 4.4, 5.4 and 6.0. A manifest-aware 6.x driver
proposes the marker `00 00 01 FF` beside its classic slots and chooses
6.0 from the version menu; a 5.x driver (the rest of this tree's smoke)
negotiates 5.4. This script pins the offer with the driver's own view of
the connection: the negotiated version, one successful query, and one
failing query in the 6.0 GQL FAILURE shape.

``scripts/bolt-smoke.sh`` provisions this 6.x driver beside the pinned
5.28.8 one (the 5.4 smoke and the doc examples) with
``pip install --target`` and runs this script with that directory on
``PYTHONPATH``, so the two driver versions never mix in one process. The
topology is the lane's one source: ``RELATE_BOLT_PORT_IDENTITY`` is the
``--bolt-identity`` server, exported beside its spawn.
"""
from neo4j import GraphDatabase
from neo4j.exceptions import AuthError, ClientError

from _topology import bolt_uri

AUTH = ("neo4j", "unused")

# The GQL status of a rejected credential (the repo's unauthorized status).
UNAUTHORIZED_GQL_STATUS = "42NFF"


def check_failing_query(driver):
    # One failing query: the 6.0 FAILURE names `neo4j_code` (never the
    # classic `code`), which the driver surfaces as the error's code.
    try:
        driver.execute_query("RETURN $missing AS x")
        raise AssertionError("a missing parameter must fail")
    except ClientError as exc:
        assert exc.code == "Neo.ClientError.Statement.ParameterMissing", exc.code


def check_wrong_credentials():
    # A code-only failure at 6.0: the auth refusal must carry the GQL
    # fields too, or the driver throws the message away and hydrates the
    # `50N42` unknown-error fallback (neo4j.exceptions._hydrate_gql).
    auth = ("relate", "definitely-wrong")
    driver = GraphDatabase.driver(bolt_uri("RELATE_BOLT_PORT_AUTH_IDENTITY"), auth=auth)
    try:
        # The driver authenticates while it acquires the connection, so the
        # first interaction may raise; either way it must be the AuthError.
        try:
            version = driver.get_server_info().protocol_version
            assert version == (6, 0), f"expected Bolt 6.0, negotiated {version!r}"
            driver.execute_query("RETURN 1 AS n")
            raise AssertionError("wrong credentials must fail")
        except AuthError as exc:
            assert exc.gql_status == UNAUTHORIZED_GQL_STATUS, (
                f"expected the unauthorized status, got {exc.gql_status!r} "
                f"({exc.message!r})"
            )
            assert exc.message != "An unknown error occurred", exc.message
            assert "unauthorized" in exc.message.lower(), exc.message
    finally:
        driver.close()


def main():
    driver = GraphDatabase.driver(bolt_uri("RELATE_BOLT_PORT_IDENTITY"), auth=AUTH)
    try:
        # The manifest handshake let this 6.x driver choose 6.0.
        version = driver.get_server_info().protocol_version
        assert version == (6, 0), f"expected Bolt 6.0, negotiated {version!r}"

        # One successful query.
        records, _, _ = driver.execute_query("RETURN 1 AS n")
        assert records[0]["n"] == 1, records

        check_failing_query(driver)
    finally:
        driver.close()
    check_wrong_credentials()
    print(
        "bolt 6.0 driver smoke: negotiated 6.0, one successful and one failing "
        "query, and a GQL-shaped auth failure"
    )


if __name__ == "__main__":
    main()
