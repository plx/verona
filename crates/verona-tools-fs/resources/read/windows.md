Pass a path and one or more case-sensitive literals. For example,
`{"path":"src/retry.rs","patterns":["retry","limit"],"before":1,"after":1}`
selects one line on each side of any hit. Both counts default to zero.
Overlapping windows merge. Each hit line appears once.

Check scan coverage before concluding that a phrase is absent. A stopped
scan says nothing about later lines. A view may also omit windows. Use a
fresh ordinary read to check the current source before replacing a file.
