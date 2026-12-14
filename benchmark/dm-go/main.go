package main

import (
	"database/sql"
	"fmt"
	"time"

	_ "dm"
)

func main() {
	db, err := sql.Open("dm", "dm://SYSDBA:SYSDBA001@127.0.0.1:5236?autoCommit=true")
	if err != nil {
		panic(err)
	}
	defer db.Close()

	// A: 2000 single-row SELECT round trips
	var v int
	t := time.Now()
	for i := 0; i < 2000; i++ {
		if err := db.QueryRow("SELECT 1 FROM DUAL").Scan(&v); err != nil {
			panic(err)
		}
	}
	a := time.Since(t).Milliseconds()

	// B: 1000 parameterized INSERTs (prepared, auto-commit)
	stmt, err := db.Prepare("INSERT INTO DMBENCH VALUES (?, ?)")
	if err != nil {
		panic(err)
	}
	t = time.Now()
	for i := 0; i < 1000; i++ {
		if _, err := stmt.Exec(i, fmt.Sprintf("name-%d", i)); err != nil {
			panic(err)
		}
	}
	stmt.Close()
	b := time.Since(t).Milliseconds()

	// C: fetch 20000 rows, single query
	t = time.Now()
	rows, err := db.Query("SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000")
	if err != nil {
		panic(err)
	}
	n := 0
	var x, y int
	for rows.Next() {
		if err := rows.Scan(&x, &y); err != nil {
			panic(err)
		}
		n++
	}
	rows.Close()
	c := time.Since(t).Milliseconds()

	fmt.Printf("A=%d B=%d C=%d rows=%d\n", a, b, c, n)
	db.Exec("DELETE FROM DMBENCH")
}
