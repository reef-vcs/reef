section: Fixed

- The brief `reef status`, printed on a pipe, names who is built on your change and, past the ten it lists, how many in all; the brief `reef here` gains that count (#771).
- After `jj workspace forget`, `reef here`, `reef status` and `ws inspect` no longer answer that nobody is built on a change when they cannot tell. A forgotten workspace whose change is abandoned, as jj abandons an empty one, may or may not be built on yours, so they say who is could not be read until it is released or its lease lapses (#771).
