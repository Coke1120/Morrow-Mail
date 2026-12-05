# Native Translate window in the Rust development fixture

Track this slice under [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). The Electron reference is [host/translate-window.js](../../host/translate-window.js). WKWebView and WebView2 both load the existing renderer with `?role=translate`. The native host binds the renderer to the window ID before dispatch. Opening the same request again closes its previous window. Closing a window removes its snapshot from memory.

| Translate channel | Native fixture behavior |
| --- | --- |
| `translate:open` | Mail and Reader can open a native window with a sanitized seed. Returns the new window ID. |
| `translate:pullSeed` | The Translate renderer reads its current snapshot. Other roles receive null. |
| `translate:report` | Mail and Reader can report progress, node results, errors and completion by request ID. Unknown or closed requests acknowledge without publishing an update. |

| Event | Recipient |
| --- | --- |
| `translate:update` | The matching Translate window only, with a sequence number and a complete snapshot. |

The development fixture uses synthetic reports and the existing read-only theme and accent preferences. A Translate window cannot report or open another translation. The Electron host continues to handle translation providers and cancellation. The Rust fixture bounds incoming IPC, original text, retained node text and rendered translation. No translation content is persisted by the window host.

Run the desktop launcher's existing `--smoke` mode on each platform. It checks seed sanitation, updates in the unchanged renderer, invalid roles, replacing a window and closing it while another translation remains live.

The disposable checkpoint smoke also verifies that Compose can read its synthetic recipient suggestions and Translate rejects the same request.
