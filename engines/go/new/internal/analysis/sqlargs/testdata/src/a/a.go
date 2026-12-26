package a

import (
	"context"
	"database/sql"
	"fmt"
)

func values(ctx context.Context, db *sql.DB, tx *sql.Tx, id int, more []any) {
	db.Query("SELECT name FROM users WHERE id = ? AND age > ?", id)             // want `the query has 2 placeholders and gets 1 value, so this always fails`
	db.QueryContext(ctx, "SELECT name FROM users WHERE id = $1 OR up = $1", id) // once is enough
	tx.Exec("UPDATE users SET a = $1, b = $3 WHERE c = $2", id, 2)              // want `the query has 3 placeholders and gets 2 values`
	db.Exec("DELETE FROM users WHERE name = 'who?' -- ?\n AND id = ?", id)      // in a text
	db.Exec("DELETE FROM users WHERE name = 'it''s ?'", id)                     // want `the query has no placeholder and gets 1 value`
	db.Exec("DELETE FROM users WHERE id = :id AND b = @b", sql.Named("id", id)) // by name
	db.Exec("INSERT INTO a VALUES (?, ?)", more...)                             // who knows
	db.Exec(fmt.Sprintf("INSERT INTO a VALUES (%s)", "?"), id, id)              // nor here
	db.Exec("SELECT a ? 'b' FROM c")                                            // an operator
	db.Exec("SELECT $body$ ? $1 $body$, a::text, b[1] FROM c")                  // in a text too
	db.Exec("SELECT ?; SELECT ?", 1)                                            // two at once
	query := "SELECT a FROM b WHERE c = ?"
	db.Query(query) // want `the query has 1 placeholder and gets no value`
	changed := "SELECT a FROM b WHERE c = ?"
	changed += " AND d = ?"
	db.Query(changed, 1, 2)

	stmt, err := db.Prepare("INSERT INTO a (b, c) VALUES (?, ?)")
	if err != nil {
		return
	}
	stmt.Exec(1, 2)
	stmt.ExecContext(ctx, 1) // want `the query has 2 placeholders and gets 1 value`
}

func columns(db *sql.DB, a, b, c *string) {
	db.QueryRow("SELECT a, b FROM t").Scan(a) // want `the query gives 2 columns, and this reads 1, so it always fails`
	db.QueryRow("SELECT coalesce(a, b), count(*) AS n, 2 * 3 FROM t").Scan(a, b, c)
	db.QueryRow("SELECT * FROM t").Scan(a)
	db.QueryRow("SELECT t.*, b FROM t").Scan(a, b, c)
	db.QueryRow("SELECT DISTINCT * FROM t").Scan(a, b, c)
	db.QueryRow("SELECT DISTINCT a FROM t").Scan(a, b)                                 // want `the query gives 1 column, and this reads 2`
	db.QueryRow("INSERT INTO t (a, b, c) VALUES ($1, 2, 3) RETURNING a, b", 1).Scan(a) // want `the query gives 2 columns, and this reads 1`
	db.QueryRow("INSERT INTO t SELECT a, b, c FROM u RETURNING a").Scan(a)
	db.QueryRow("WITH x AS (SELECT a, b, c FROM t) SELECT a, (SELECT b FROM u) FROM x").Scan(a, b)
	db.QueryRow("SHOW TABLES").Scan(a, b)
	db.QueryRow("SELECT EXISTS(SELECT 1, 2 FROM t WHERE a = 1)").Scan(a)
	db.QueryRow("SELECT a, b FROM t UNION SELECT c, d FROM t").Scan(a, b)
	rows, err := db.Query("SELECT a, b, c FROM t")
	if err != nil {
		return
	}
	defer rows.Close()
	for rows.Next() {
		rows.Scan(a, b, c)
		rows.Scan(a, b) // want `the query gives 3 columns, and this reads 2`
	}
	row := db.QueryRow("SELECT a FROM t")
	if a == b {
		row = db.QueryRow("SELECT a, b FROM t")
	}
	row.Scan(a, b)
}
