# Reading structs from JSON objects only: not worth it

Decided on 26 December 2026. Don't start it again without a new reason.

serde's derive reads a struct from `{"a":1}` and also from `[1]`, its fields in order. The idea was a reader that knows only the first form, so that a thread holds less code. A second idea, a flat struct behind `ContentBlock`'s reader, went with it.

**Why not.** It saves 18.1 KiB for certain. serde's own list code would shrink too, by at most 34 KiB, and nobody can say by how much, since real lists need some of it. Linux maps the program in pieces of 64 KiB, so in most states a thread would not hold a piece less. In return cielR would refuse input that it reads today, in 9 kinds of messages from 5 kinds of senders.

The bytes are the unused list form in functions that a thread runs until after a turn, traced in a build of db21947c (climb/s6 with the first parts of #182 and #184). About 4.4 of the 26 KiB could not be assigned to a type. "`[]` today" says whether an empty array passes, which it does when every field has a default. A test tried the arrays named here on 4f31eeaa.

| Types | Who writes the JSON | An array possible? | `[]` today | Bytes |
|---|---|---|---|---|
| Arguments of `grep`, `find`, `read`, `bash`, `ls`, `write`, and the repair for a broken `edit` | the model | No effect: `is_object` refuses arrays before serde sees them | refused | 2,935 |
| Arguments of `edit`, `todo_write`, `ask_user`, `propose_plan`, with the replacements and todos in them | the model | Yes, inside: `"edits":[["old","new"]]` works | refused at the top | 1,014 |
| Status cache, model rows, sign-in file, stored prefix, settings and tools in the log | cielR | No, it writes objects only | `ConfigBody` passes | 6,334 |
| Events, responses, usage and items of ChatGPT and Anthropic, also read back from the log | the provider | No, both document objects | usage, response and parts pass | 2,411 |
| `Envelope`, prompt, resume, fork, new, set option, background stop, `_meta`, content blocks | Ciel or another ACP client | No for ACP. JSON-RPC allows params by position, and `"params":["s"]` works by accident | refused | 4,050 |
| `initialize` and the capabilities in it | Ciel or another ACP client | Yes: a client in PHP or Lua can write an empty object as `[]` | passes | 390 |
| HTTP MCP server and its headers | Ciel or another ACP client | Perhaps: `["Authorization","…"]` pairs work | refused | 806 |
| `Message`, `Page`, the answer to `initialize`, text and image blocks | an MCP server | A batch is an array, and cielR ignores it | refused or ignored | 1,325 |
| `Tool` with its `annotations`, `CallResult` | an MCP server | Yes: PHP servers send `[]` for an empty object | annotations and result pass | 683 |
| An entry of `mcp.json` | the user | No | refused | 1,469 |
| `mcp.json` as a whole | the user | An empty `[]` is silent | passes | 8 |

The 18.1 KiB are the rows without a "Yes" or "Perhaps", except the last one. Types that only the Claude route reads were not counted.

Whoever writes a reader by hand for another reason should keep `[]` working for `initialize` with its capabilities, for a tool's `annotations` and for a `tools/call` result.
