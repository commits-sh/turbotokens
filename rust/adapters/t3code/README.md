# T3-linked sessions

T3 Code can link to a Claude Code or Codex thread that already has history. This view includes the **whole linked session** in the selected dates, including work outside T3. Its tokens are already in the native provider reports and never enter combined totals a second time.

```sh
turbotokens t3code daily --json --offline
turbotokens t3code weekly --offline
turbotokens t3code monthly --offline
turbotokens stream --agent t3code --insights --offline
```

## Check coverage

The reader opens the local [T3 Code v2 database](https://github.com/pingdotgg/t3code/blob/main/docs/user/thread-migration.md) read-only when you explicitly select `t3code`. Set `T3CODE_STATE_DB` to override `$T3CODE_HOME/userdata/statev2.sqlite`. The default is `~/.t3/userdata/statev2.sqlite`.

`coverage.claudeLinks` and `coverage.codexLinks` count distinct strong native references for each driver. `coverage.localSessionsWithUsage` is the number with readable usage before date filtering. A missing local log, a weak link, a different driver or an older database can leave gaps. T3 on a remote host may keep the provider logs there too. Run the reader where those files live.

The provider-thread projection supplies identity. It supplies no token estimates. From that projection, the reader retains matching native UUIDs and driver names. It never queries the T3 messages table. Native files supply counts and prices.

- [Claude Code](../claude) includes the matching session file and its named subagent files.
- [Codex](../codex) includes the matching UUID or rollout filename. A fork can consult its parent's usage prefix to avoid counting replayed history. Unlinked parents contribute no rows.

`providers.claude` and `providers.codex` give per-provider totals for the filtered interval. Raw live sessions use temporary labels such as `codex-1`. Removing a link can lower the view's total. Use [replacement snapshots](../../../docs/usage.md#track-current-totals) and keep this view separate from its provider totals on the same device.
