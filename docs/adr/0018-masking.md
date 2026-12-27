# 0018: masking as the user says

Date: 2026-12-27. Status: accepted (that masking is on by default and can
be configured, by pattern and by output, is the plan's, PLAN.md section 8;
how is the author's). Builds on [0013](0013-tm-command-line.md) and
[0017](0017-mcp-server.md).

## Decisions

1. **One text file**, `~/.config/tm/redact`, beside tm's list of hosts and
   read as that is: a rule a line, `#` for comments. All three programs
   read it. Not options: a pattern on a command line is on show in `ps`,
   and has to be repeated for each program.
2. **Rules say what they mask in the terms of the ones built in**, and not
   as regular expressions: a name (`name`), an option of a program
   (`option`), how a token begins (`starts`), a program to say nothing of
   (`hide`). So a rule holds in every form that the built-in ones know:
   `name pin` is for `--pin x`, `--db-pin=x`, `DB_PIN=x` and
   `{"pin": "x"}`, also inside `sh -c`. An expression would have to be
   written for each, against text whose quoting it does not know, and one
   that nearly fits shows the secret. The cost stays linear.
3. **`keep` takes a name back** from the built-in rules, for a
   `--max-key 7` that is no secret. `name` comes before it.
4. **A line that is not understood is an error**, and the program does not
   start. A rule that was passed over would show what the user believes is
   masked. So is a link to a file that is not there. `tmcore run` ends
   with 3, which systemd does not restart. What masks nothing does not read
   the file: `--no-redact` of `tm`, `tmcore query` and `tmcore stdio`, and
   answers from history. Without `HOME` there is no file; `tmcore` says so.
5. **Three levels**: `plain`, `masked`, `hidden`. Hidden leaves the program
   and `***`, for those who trust no heuristic.
6. **Three outputs**: `history`, `terminal`, `mcp`, each `masked` unless
   said otherwise. The user's file can set `mcp plain`: it is a local
   program that the user starts, and what is asked for is written down
   where they look. The model cannot ask for it. MCP over HTTP does not
   take its level from here; it has an output of its own, `mcp-http`
   ([0019](0019-mcp-over-http.md)), as PLAN.md asks.
7. **`history` can only take away**. The recorder masks as it collects, so
   what it serves live is masked by the rules too; `tmcore run
   --no-redact` with `output history masked` is how to have plain live
   data and none in files. `history plain` is an error that says so.
8. **`tm --no-redact` comes before the file**, which is then not read: it
   is what was asked for just now.
9. **Front ends mask what they are given again** (ADR 0013), with the
   rules of the machine they run on. So a rule that masks holds for all
   hosts at once, also for those that read no file (the probe) and for
   what was recorded before there was a rule. One that shows more (`keep`,
   `plain`) cannot bring back what the other end has masked: `keep` has to
   be in the file there too.
10. **Rules for programs come after all others and can only mask more.**
   They hold from where the program is first named to the end of the
   command line, whatever else is named or separated there. Where a
   command ends is a guess that hostile or merely odd quoting defeats,
   and the first version of this, which guessed, showed secrets. For the
   same reason, a value inside one argument (`sh -c`) that has a quote or a
   backslash about it is masked with all that follows it there.

## Consequences

- A recorder has to be restarted for a changed file. The front ends read
  it each time they start.
- What was recorded before a rule stays in the files until it is too old.
  `tmcore query --at` prints it as it was recorded.
- `hide` and `option` go by the program's name wherever it stands, so that
  `sudo vault`, `sh -c "vault ..."` and the title `vault: ...` are found.
  `grep vault notes` is hidden too, and in `backup; tar -k f` the `f` is
  masked by a rule for backup's `-k`.
- Short options in a group are options of their own: `-vk x` needs a rule
  `option backup -vk`.
- Names match by whole words: `name pin` does not find `DBPIN`.
- A `starts` rule knows a token by its beginning, and masks to the end of
  the letters, digits and `_-.+/=~` that follow. It is not looked for in
  the middle of a word, except behind a short option or a `%3D`.
- `keep key` shows every name that ends in "key", private ones included.
- `hidden` is by the first argument, up to a blank. A program that writes
  a secret there without one still shows it.
- A process's name, cgroup and start are never masked.
