# What a session of cielR runs (attempt `climb/hot-code`)

A breakpoint at every instruction of the shipped musl binary notes which code runs. "Bytes" are the whole sizes of the functions that run, because the layout keeps those in memory. In brackets is what of them really runs. Every function counts in the first phase it runs in.

- open: until an empty thread is open. turn: the first turn and a second one, text only. tools: later turns with read, grep, find, ls, edit, write, bash, todo_write and calls side by side. long: a new process that resumes a thread of 8 turns, and 1 turn in it. It shows only what the 3 phases before did not run.
- "main" is 61688f2. "together" is main with #81, #70, #74, #77, #78 and the layout.

## Totals in KiB

| | open | turn | tools | long |
|---|---|---|---|---|
| main |  494 (199) | 1001 (394) | 812 (322) | 105 (41) |
| together |  408 (168) | 736 (317) | 381 (131) | 85 (34) |

## By purpose, main, in KiB

| Purpose | open | turn | tools | long |
|---|---|---|---|---|
| regex + glob + ignore | 0 (0) | 0 (0) | 422 (176) | 0 (0) |
| tls + certificates | 38 (16) | 262 (140) | 0 (0) | 0 (0) |
| http client | 37 (13) | 259 (82) | 0 (0) | 0 (0) |
| cielr: engine | 47 (24) | 155 (65) | 57 (19) | 21 (9) |
| tokio | 80 (36) | 61 (25) | 79 (33) | 28 (11) |
| json: derived reading | 51 (15) | 64 (19) | 12 (3) | 26 (8) |
| cielr: tools | 8 (5) | 7 (3) | 137 (51) | 0 (0) |
| std | 42 (23) | 13 (7) | 29 (14) | 1 (1) |
| cielr: model | 4 (2) | 65 (17) | 0 (0) | 6 (3) |
| cielr: acp | 50 (16) | 15 (4) | 4 (2) | 0 (0) |
| cielr: auth, status, main | 58 (15) | 0 (0) | 0 (0) | 0 (0) |
| C and assembly | 23 (15) | 16 (9) | 16 (7) | 0 (0) |
| json: writing | 17 (8) | 22 (6) | 11 (4) | 0 (0) |
| cielr: mcp | 7 (1) | 32 (4) | 7 (1) | 0 (0) |
| cielr: session | 9 (4) | 7 (3) | 3 (2) | 22 (9) |
| cielr: prompt | 15 (6) | 17 (6) | 0 (0) | 0 (0) |
| maps | 4 (1) | 1 (0) | 16 (4) | 0 (0) |
| cielr: approvals | 0 (0) | 2 (0) | 10 (5) | 0 (0) |
| format + float + unicode | 3 (1) | 2 (1) | 0 (0) | 0 (0) |
| json: Value | 1 (0) | 0 (0) | 5 (1) | 0 (0) |
| drop glue | 1 (0) | 2 (0) | 3 (1) | 0 (0) |
| total | 494 (199) | 1001 (394) | 812 (322) | 105 (41) |

## By purpose, together, in KiB

| Purpose | open | turn | tools | long |
|---|---|---|---|---|
| cielr: engine | 46 (24) | 147 (62) | 57 (20) | 27 (12) |
| tls + certificates | 37 (16) | 229 (126) | 0 (0) | 0 (0) |
| cielr: tools | 2 (1) | 15 (8) | 174 (61) | 0 (0) |
| json: derived reading | 51 (15) | 58 (17) | 12 (3) | 26 (8) |
| cielr: model | 5 (3) | 76 (23) | 0 (0) | 9 (4) |
| http client | 5 (2) | 75 (33) | 1 (1) | 0 (0) |
| std | 36 (19) | 14 (9) | 26 (11) | 2 (1) |
| cielr: acp | 52 (20) | 15 (4) | 9 (3) | 0 (0) |
| tokio | 45 (22) | 9 (4) | 17 (6) | 0 (0) |
| cielr: auth, status, main | 54 (13) | 2 (1) | 0 (0) | 0 (0) |
| C and assembly | 22 (14) | 14 (9) | 15 (7) | 0 (0) |
| json: writing | 17 (8) | 22 (6) | 11 (4) | 0 (0) |
| cielr: mcp | 7 (1) | 31 (4) | 7 (1) | 0 (0) |
| cielr: session | 10 (4) | 7 (3) | 4 (3) | 21 (9) |
| cielr: prompt | 13 (5) | 15 (5) | 0 (0) | 0 (0) |
| regex + glob + ignore | 0 (0) | 0 (0) | 19 (1) | 0 (0) |
| maps | 4 (1) | 1 (0) | 13 (4) | 0 (0) |
| cielr: approvals | 0 (0) | 2 (0) | 10 (5) | 0 (0) |
| format + float + unicode | 3 (1) | 2 (1) | 0 (0) | 0 (0) |
| json: Value | 1 (0) | 0 (0) | 5 (1) | 0 (0) |
| drop glue | 0 (0) | 2 (0) | 2 (1) | 0 (0) |
| total | 408 (168) | 736 (317) | 381 (131) | 85 (34) |

## By crate, main (functions, KiB, KiB that run)

```
crate                                   open                  turn                 tools                  long
cielr                     62   176.0    66.7    99   284.6    96.9    59   206.3    74.5    14    46.9    21.3
core                      60    53.5    16.5   147    99.4    26.3   107    57.5    22.5    20    18.4     5.0
tokio                     81    70.0    32.5    84    58.3    25.1    74    73.8    31.3    33    26.6    10.7
regex_automata             0     0.0     0.0     1     0.0     0.0    60   177.8    82.9     0     0.0     0.0
rustls                     6     4.4     1.3   116   161.6    70.0     0     0.0     0.0     0     0.0     0.0
regex_syntax               0     0.0     0.0     0     0.0     0.0    55    93.3    35.6     0     0.0     0.0
serde_json                36    34.8    14.2    26    34.1    13.9    10    11.0     3.9     1     0.3     0.1
std                       78    48.6    21.8     8     2.4     1.8    28    21.4     9.5     2     0.2     0.2
C/asm                    115    18.2    12.8    63    50.8    46.7    23     2.8     1.5     0     0.0     0.0
alloc                     54    13.5     6.8    56    13.0     6.7    87    32.3    12.8     4     6.9     2.7
hyper_util                 2    10.5     2.4    17    53.9    22.7     0     0.0     0.0     0     0.0     0.0
reqwest                    5    17.5     8.2    18    46.5    17.2     0     0.0     0.0     0     0.0     0.0
ignore                     0     0.0     0.0     0     0.0     0.0    15    50.5    14.7     0     0.0     0.0
hyper                      0     0.0     0.0    23    38.0    11.1     1     0.1     0.1     0     0.0     0.0
aho_corasick               0     0.0     0.0     0     0.0     0.0    25    37.8    16.8     0     0.0     0.0
http                       8     7.5     2.9    22    25.3     6.2     0     0.0     0.0     0     0.0     0.0
futures_util               0     0.0     0.0     3    31.2     9.2     0     0.0     0.0     0     0.0     0.0
url                        0     0.0     0.0    12    30.5     4.5     0     0.0     0.0     0     0.0     0.0
webpki                     7    12.5     4.9    14    12.1     3.7     0     0.0     0.0     0     0.0     0.0
hashbrown                  4     4.3     1.4    10     8.0     2.7     9     9.5     4.6     0     0.0     0.0
ring                       0     0.0     0.0    31    20.9    16.2     0     0.0     0.0     0     0.0     0.0
globset                    0     0.0     0.0     0     0.0     0.0     8    15.1     2.8     0     0.0     0.0
str                        2     0.7     0.2     7     3.4     1.8     3     5.6     1.2     0     0.0     0.0
rustls_native_certs        4     8.0     1.8     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
memchr                     0     0.0     0.0     4     2.9     0.2     6     5.0     2.5     0     0.0     0.0
walkdir                    0     0.0     0.0     0     0.0     0.0     5     7.8     2.5     0     0.0     0.0
rustls_pki_types           3     3.9     1.9     6     3.4     1.4     0     0.0     0.0     0     0.0     0.0
serde                      1     0.2     0.1     2     0.6     0.3     2     0.6     0.4     3     5.4     1.5
httparse                   0     0.0     0.0     5     4.3     2.3     0     0.0     0.0     0     0.0     0.0
total                    549   493.6   199.3   809  1001.4   393.9   582   811.6   322.3    77   104.6    41.4
```

## By crate, together (functions, KiB, KiB that run)

```
crate                                   open                  turn                 tools                  long
cielr                     69   190.8    72.2   141   363.8   135.6    70   239.5    83.7    23    54.3    24.4
core                      53    53.1    15.9   115    76.3    20.3    65    34.6    14.0    17    17.2     4.7
rustls                     5     2.4     1.4   110   135.3    59.2     0     0.0     0.0     0     0.0     0.0
serde_json                36    34.8    14.2    23    27.9    11.4    10    11.0     3.9     1     0.3     0.1
C/asm                    114    18.1    12.7    61    50.6    46.5    23     2.8     1.5     0     0.0     0.0
std                       63    34.2    16.9     9     3.6     2.7    27    25.5     9.1     2     0.2     0.2
tokio                     54    34.8    18.0    15     9.1     4.2    22    14.1     5.0     0     0.0     0.0
alloc                     44    11.3     5.6    38    10.0     5.5    26    17.2     5.0     5     7.3     2.8
webpki                     6     9.7     4.7    14    12.1     3.7     0     0.0     0.0     0     0.0     0.0
ring                       0     0.0     0.0    31    20.9    16.2     0     0.0     0.0     0     0.0     0.0
ignore                     0     0.0     0.0     0     0.0     0.0     1    17.0     0.2     0     0.0     0.0
hashbrown                  4     4.3     1.4     3     2.1     0.7     5     5.3     2.3     0     0.0     0.0
rustls_native_certs        3     9.6     3.2     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
str                        2     0.7     0.2     6     3.3     1.6     2     4.6     0.9     0     0.0     0.0
memchr                     0     0.0     0.0     4     2.9     1.3     8     5.5     3.0     0     0.0     0.0
serde                      1     0.2     0.1     2     0.6     0.3     2     0.6     0.4     3     5.4     1.5
rustls_platform_verifi     0     0.0     0.0     3     6.5     2.0     0     0.0     0.0     0     0.0     0.0
httparse                   0     0.0     0.0     4     3.3     1.7     0     0.0     0.0     0     0.0     0.0
rustls_pki_types           0     0.0     0.0     5     3.2     1.3     0     0.0     0.0     0     0.0     0.0
bool                       2     1.4     0.4     0     0.0     0.0     1     0.7     0.2     0     0.0     0.0
u16                        0     0.0     0.0     2     2.1     0.2     0     0.0     0.0     0     0.0     0.0
base64                     0     0.0     0.0     0     0.0     0.0     2     1.8     1.4     0     0.0     0.0
std_detect                 0     0.0     0.0     1     1.7     1.6     0     0.0     0.0     0     0.0     0.0
u64                        2     0.9     0.3     2     0.6     0.4     0     0.0     0.0     0     0.0     0.0
getrandom                  1     0.7     0.2     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
u8                         1     0.1     0.1     0     0.0     0.0     1     0.4     0.3     0     0.0     0.0
u32                        1     0.4     0.2     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
mio                        2     0.3     0.1     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
i32                        1     0.3     0.1     0     0.0     0.0     0     0.0     0.0     0     0.0     0.0
total                    465   408.2   167.9   592   736.0   316.5   265   380.5   130.7    51    84.8    33.6
```

## The largest 40 functions, main

| Function | Phase | Bytes | Runs |
|---|---|---|---|
| `regex_automata::meta::strategy::new` | tools | 79,064 | 58% |
| `<cielr::engine::native::Turn<_, _>>::run::{closure#0}` | turn | 38,759 | 53% |
| `<cielr::tools::input::Input>::parse` | tools | 34,980 | 19% |
| `cielr::main` | open | 28,601 | 10% |
| `<rustls::client::tls13::ExpectFinished as rustls::common_state::State<rustls::client::client_conn::ClientConnectionDat` | turn | 24,569 | 68% |
| `<futures_util::future::future::Map<futures_util::future::try_future::MapErr<hyper::client::conn::http1::upgrades::Upgr` | turn | 24,494 | 22% |
| `<cielr::acp::client::ClientRequest>::parse` | open | 22,717 | 23% |
| `<cielr::engine::native::Turn<_, _>>::run_call::{closure#0}` | tools | 22,514 | 24% |
| `<hyper_util::client::legacy::client::Client<reqwest::connect::Connector, reqwest::async_impl::body::Body>>::send_reque` | turn | 21,269 | 45% |
| `cielr::tools::grep::grep` | tools | 20,730 | 34% |
| `<regex_automata::nfa::thompson::compiler::Compiler>::c` | tools | 20,014 | 11% |
| `cielr::tools::run::{closure#0}::{closure#1}` | tools | 18,221 | 53% |
| `<cielr::model::responses::Client<_>>::send_on::<<cielr::engine::native::Turn<_, _>>::request::{closure#0}::{closure#1}` | turn | 17,988 | 27% |
| `cielr::model::responses::write_body::{closure#0}` | turn | 17,260 | 8% |
| `cielr::tools::bash::run::{closure#0}` | tools | 16,783 | 36% |
| `<cielr::engine::native::Turn<_, _>>::granted::{closure#0}` | tools | 16,714 | 27% |
| `rustls::client::hs::emit_client_hello_for_retry` | turn | 16,708 | 23% |
| `<ignore::gitignore::GitignoreBuilder>::build` | tools | 16,143 | 1% |
| `<reqwest::async_impl::client::ClientBuilder>::build` | open | 14,866 | 43% |
| `<cielr::session::record::Record as ser::Serialize>::serialize::<&mut json::ser::Serializer<&mut Vec<u8>>>` | turn | 14,554 | 16% |
| `<rustls::conn::ConnectionCore<rustls::client::client_conn::ClientConnectionData>>::process_new_packets` | turn | 14,353 | 40% |
| `cielr::model::responses::view` | turn | 13,878 | 25% |
| `cielr::status::read` | open | 13,822 | 31% |
| `<regex_automata::nfa::thompson::compiler::Compiler>::build_many_from_hir::<&regex_syntax::hir::Hir>` | tools | 13,231 | 44% |
| `<tokio::task::local::LocalSet>::run_until::<cielr::acp::serve<cielr::acp::main::{closure#0}>::{closure#3}>::{closure#0` | open | 12,725 | 39% |
| `cielr::acp::prompt::build` | turn | 12,690 | 18% |
| `<cielr::acp::server::Agent<cielr::engine::native::Native<_>>>::request` | open | 12,608 | 21% |
| `<hyper::proto::h1::dispatch::Dispatcher<hyper::proto::h1::dispatch::Client<reqwest::async_impl::body::Body>, reqwest::` | turn | 11,652 | 19% |
| `tokio::runtime::task::raw::poll::<tokio::runtime::blocking::task::BlockingTask<cielr::tools::find::run::{closure#0}::{` | tools | 11,406 | 46% |
| `<rustls::msgs::handshake::ClientExtensions as rustls::msgs::codec::Codec>::encode` | turn | 11,287 | 39% |
| `<cielr::acp::common::ContentBlock as de::Deserialize>::deserialize::<&mut json::de::Deserializer<json::read::StrRead>>` | turn | 11,182 | 13% |
| `<json::ser::Compound<&mut Vec<u8>, json::ser::CompactFormatter> as ser::SerializeMap>::serialize_value::<cielr::acp::a` | open | 10,977 | 37% |
| `<reqwest::async_impl::request::RequestBuilder>::send` | turn | 10,960 | 45% |
| `<core[ed37fd7903368ee]::iter::adapters::filter_map::FilterMap<into_iter::IntoIter<cielr::mcp::config::Entry>, cielr::m` | turn | 10,884 | 0% |
| `<http::header::name::StandardHeader>::from_bytes` | turn | 10,876 | 3% |
| `fe_loose_invert` | turn | 10,406 | 100% |
| `<regex_syntax::hir::translate::TranslatorI as regex_syntax::ast::visitor::Visitor>::visit_post` | tools | 10,345 | 38% |
| `<cielr::engine::native::NativeThread<_>>::run_turn::<_>::{closure#0}` | turn | 10,103 | 49% |
| `<std::sys::process::unix::common::Command>::spawn` | tools | 10,048 | 28% |
| `<cielr::mcp::toolbox::Toolbox>::connect::{closure#0}` | turn | 9,833 | 26% |

## The largest 40 functions, together

| Function | Phase | Bytes | Runs |
|---|---|---|---|
| `<cielr::engine::native::Turn<_>>::run::{closure#0}` | turn | 40,318 | 50% |
| `<cielr::tools::input::Input>::parse` | tools | 34,980 | 19% |
| `cielr::main` | open | 27,834 | 9% |
| `<rustls::client::tls13::ExpectFinished as rustls::common_state::State<rustls::client::client_conn::ClientConnectionDat` | turn | 24,569 | 68% |
| `<cielr::acp::client::ClientRequest>::parse` | open | 22,717 | 23% |
| `<cielr::model::responses::Client<_>>::attempt::{closure#0}` | turn | 17,939 | 35% |
| `cielr::tools::run::{closure#0}` | tools | 17,739 | 51% |
| `<ignore::gitignore::GitignoreBuilder>::build` | tools | 17,454 | 1% |
| `<cielr::engine::native::Turn<_>>::permitted::{closure#0}` | tools | 17,094 | 26% |
| `<cielr::model::responses::Client<_>>::open::{closure#0}` | turn | 16,842 | 33% |
| `rustls::client::hs::emit_client_hello_for_retry` | turn | 16,708 | 23% |
| `<cielr::tasks::spawn_blocking<core[ed37fd7903368ee]::result::Result<cielr::tools::ToolOutput, alloc::string::String>, ` | tools | 15,343 | 17% |
| `cielr::tools::bash::run::{closure#0}` | tools | 15,207 | 39% |
| `<cielr::http::link::Tls>::poll_receive` | turn | 15,201 | 42% |
| `<cielr::engine::native::Turn<_>>::run_tools::{closure#0}::{closure#1}::{closure#0}` | tools | 15,005 | 40% |
| `<cielr::session::record::Record as ser::Serialize>::serialize::<&mut json::ser::Serializer<&mut Vec<u8>>>` | turn | 14,554 | 16% |
| `cielr::model::responses::view` | turn | 13,878 | 25% |
| `cielr::status::read` | open | 13,822 | 31% |
| `<cielr::acp::server::Agent<cielr::engine::native::Native<_>>>::serve::{closure#0}` | open | 13,195 | 26% |
| `cielr::acp::prompt::build` | turn | 12,690 | 18% |
| `<rustls::msgs::handshake::ClientExtensions as rustls::msgs::codec::Codec>::encode` | turn | 11,287 | 39% |
| `<cielr::acp::common::ContentBlock as de::Deserialize>::deserialize::<&mut json::de::Deserializer<json::read::StrRead>>` | turn | 11,182 | 13% |
| `<json::ser::Compound<&mut Vec<u8>, json::ser::CompactFormatter> as ser::SerializeMap>::serialize_value::<cielr::acp::a` | open | 10,977 | 37% |
| `cielr::tls::client_config` | open | 10,581 | 27% |
| `fe_loose_invert` | turn | 10,406 | 100% |
| `<std::sys::process::unix::common::Command>::spawn` | tools | 10,048 | 28% |
| `<cielr::engine::native::NativeThread<_>>::run_turn::{closure#0}` | turn | 9,982 | 47% |
| `<core[ed37fd7903368ee]::iter::adapters::filter_map::FilterMap<into_iter::IntoIter<cielr::mcp::config::Entry>, cielr::m` | turn | 9,330 | 0% |
| `<cielr::mcp::toolbox::Toolbox>::connect::{closure#0}` | turn | 9,274 | 23% |
| `<cielr::session::history::LogReader>::open` | long | 8,760 | 33% |
| `cielr::model::responses::encode_prefix` | turn | 8,477 | 20% |
| `<cielr::tools::walk::Walk as core[ed37fd7903368ee]::iter::traits::iterator::Iterator>::next` | tools | 7,973 | 55% |
| `<core[ed37fd7903368ee]::marker::PhantomData<Vec<cielr::acp::client::McpServer>> as de::DeserializeSeed>::deserialize::` | open | 7,823 | 4% |
| `<cielr::http::link::Link>::secured::{closure#0}` | turn | 7,788 | 47% |
| `<cielr::tools::grep::Search>::file` | tools | 7,505 | 29% |
| `<cielr::tasks::spawn_blocking<core[ed37fd7903368ee]::result::Result<cielr::tools::ToolOutput, alloc::string::String>, ` | tools | 7,480 | 37% |
| `<cielr::auth::store::Store>::read` | open | 7,465 | 34% |
| `cielr::engine::native::bodies::blob_item` | long | 7,456 | 27% |
| `<cielr::prompt::SystemPrompt>::read` | turn | 7,418 | 35% |
| `<cielr::http::Client>::connect::{closure#0}` | turn | 7,384 | 55% |

## What the bytes that never run are, in KiB

```
main
                               all                       ran    inlined, never entered             own cold path
open                           494                       199                       202                        92
turn                          1001                       394                       413                       194
tools                          812                       322                       351                       138
long                           105                        41                        40                        23
bytes of inlined bodies that never ran, by size of the body
{'>=0': 137, '>=64': 306, '>=256': 244, '>=1024': 171, '>=4096': 149}
together
                               all                       ran    inlined, never entered             own cold path
open                           408                       168                       163                        77
turn                           736                       317                       274                       146
tools                          381                       131                       184                        66
long                            85                        34                        32                        19
bytes of inlined bodies that never ran, by size of the body
{'>=0': 88, '>=64': 196, '>=256': 162, '>=1024': 119, '>=4096': 87}
```
