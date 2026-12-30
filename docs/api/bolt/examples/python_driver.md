# Example: official Python driver

```python
from neo4j import GraphDatabase

driver = GraphDatabase.driver("bolt://127.0.0.1:7687", auth=("neo4j", "unused"))
records, _, _ = driver.execute_query("RETURN 1 AS n")
assert records[0]["n"] == 1
with driver.session() as session:
    with session.begin_transaction() as tx:
        tx.run("CREATE (n:Person {name: $name})", name="Ada")
        name = tx.run("MATCH (n:Person) RETURN n.name AS name").single()["name"]
        assert name == "Ada"
        tx.commit()
driver.close()
```

Start the server first: `cargo run -p relate-cli -- serve --host 127.0.0.1 --bolt 7687 --database :memory:` (ADR-0368).

The server speaks Bolt 4.4, 5.4 and 6.0 (ADR-0484, ADR-1018): a 5.x driver negotiates 5.4 and a 6.x driver negotiates 6.0 through the manifest handshake, and this snippet works at either version.
