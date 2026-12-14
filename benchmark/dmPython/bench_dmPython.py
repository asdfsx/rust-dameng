# -*- coding: utf-8 -*-
"""Benchmark: dmPython (official Dameng python driver). Python 3.5+ compatible."""
import dmPython
import time

conn = dmPython.connect(user="SYSDBA", password="SYSDBA001",
                        server="127.0.0.1", port=5236)
conn.autocommit = 1
cur = conn.cursor()

# A: 2000 single-row SELECT round trips
t = time.time()
for _ in range(2000):
    cur.execute("SELECT 1 FROM DUAL")
    cur.fetchall()
a = int((time.time() - t) * 1000)

# B: 1000 parameterized INSERTs (autocommit)
t = time.time()
for i in range(1000):
    cur.execute("INSERT INTO DMBENCH VALUES (?, ?)", (i, "name-%d" % i))
b = int((time.time() - t) * 1000)
conn.commit()

# C: fetch 20000 rows, single query
t = time.time()
cur.execute("SELECT LEVEL, LEVEL*2 FROM DUAL CONNECT BY LEVEL <= 20000")
rows = cur.fetchall()
c = int((time.time() - t) * 1000)

print("A=%d B=%d C=%d rows=%d" % (a, b, c, len(rows)))
cur.execute("DELETE FROM DMBENCH")
conn.commit()
cur.close()
conn.close()
