section: Fixed

- `reef history` now dates commits that `reef fetch` or `reef repo register` brings in by their commit time, and leaves out those older than `[history] retention`, as it already did for an import of git refs. Before, every such commit showed as first written at the fetch or the registration (#557).
