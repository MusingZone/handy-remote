# Troubleshooting

Start with two checks:

1. **Client:** Settings → Remote → **Test connection**.
2. **Server:** `& "$env:LOCALAPPDATA\handy-remote-server\.venv\Scripts\python.exe" C:\handy-remote\server\doctor.py`
   (adjust the paths if you used another home or code folder).

## Log locations

| Where    | File                                                                                                        | Contains                                                           |
| -------- | ----------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| Client   | `%LOCALAPPDATA%\com.musingzone.handy-remote\logs\handy.log` (Settings → About → **Log Directory** opens it) | Recording, ssh command line, paste, update checks                  |
| Server   | `<home>\logs\server.log`                                                                                    | Startup, model loading, lifecycle, client connections              |
| Server   | `<home>\logs\supervisor.log`                                                                                | Server process starts, exits and restarts                          |
| Server   | `<home>\logs\server.stderr.log`, `server.stdout.log`                                                        | Raw Python output, tracebacks                                      |
| Server   | `<home>\logs\asr-YYYYMMDD.jsonl`                                                                            | Audit records per unit (contains transcript text; kept `log_days`) |
| Feedback | `%LOCALAPPDATA%\handy-remote\`                                                                              | Feedback tool logs and notices                                     |

`<home>` is `%LOCALAPPDATA%\handy-remote-server` by default.

Follow the server log live:

```powershell
Get-Content "$env:LOCALAPPDATA\handy-remote-server\logs\server.log" -Tail 30 -Wait
```

## Typical server log lines

| Line                                                                             | Meaning                                                                                                           |
| -------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `listening on 127.0.0.1:47821 (pid …; home …; config …)`                         | Server started                                                                                                    |
| `qwen model loaded in …` / `NPU preview model ready in …`                        | Final model and optional draft-model phases are measured separately                                               |
| `engine ready in 14.2s (load …; qwen device=GPU, npu previews=True, punct=True)` | Final recognition is ready; `npu previews=False` can mean the optional preview is still loading in the background |
| `warm-up done in …`                                                              | Warm-up finished; the first dictation will be fast                                                                |
| `no warm-up clip yet (…); zero-audio warm-up only`                               | Normal until you have dictated once (`warmup_capture`)                                                            |
| `NPU preview model unavailable: …`                                               | No NPU or driver problem; previews run on the GPU instead                                                         |
| `punctuation model unavailable: …`                                               | Punctuation falls back to pause length; run `setup.ps1` again to download it                                      |
| `engine unloaded (idle 2.0 h)` / `engine unloaded (night)`                       | Lifecycle unload; the next dictation reloads (normally tens of seconds, with a bounded 300 s wait)                |
| `offline window over: reloading`                                                 | End of `offline_window`                                                                                           |
| `lexicon loaded: N hotwords, M replacements`                                     | Lexicon (re)loaded                                                                                                |
| `lexicon reload failed …`                                                        | Broken `lexicon.json` edit; the previous version is still active                                                  |
| `client connected …` / `client closed …` / `client gone …`                       | A dictation session through the SSH relay                                                                         |
| `qwen failed (…); rebuilding infer requests and retrying`                        | GPU inference error; the server recovers on its own                                                               |
| `engine failed`                                                                  | Models could not load; the server exits and the supervisor restarts it. See the traceback in `server.stderr.log`  |
| `bound to …: the protocol has no authentication; prefer 127.0.0.1 + ssh -W`      | `bind` is not loopback. Change it back unless you know why                                                        |

`supervisor.log` shows `server started pid=…` and `server exited code=… after …s`. Repeated quick
exits mean the server cannot start; look at `server.stderr.log`.

## Test connection results

| Result                                                                               | Meaning / fix                                                                                                                                          |
| ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Connected in … ms; the server answered in … ms.` + `Models are loaded.`             | All good                                                                                                                                               |
| … + `Models are unloaded; they load on the first dictation (a few seconds).`         | All good; the models were unloaded by the idle timer                                                                                                   |
| … + `The server is an older version and reports no details.`                         | Works; update the server for status details                                                                                                            |
| `Connection failed: no ssh executable was found; install the Windows OpenSSH client` | Install it (see [CLIENT-SETUP.md](CLIENT-SETUP.md)) or set **ssh program**                                                                             |
| `Connection failed: no answer within 20 s`                                           | Server PC unreachable or asleep, or the server is not running. Check `ssh user@server` by hand                                                         |
| `Connection failed: the connection closed: …`                                        | SSH worked but nothing listens on the server port: start the task (`scripts\restart_server.ps1`)                                                       |
| `Permission denied (publickey…)`                                                     | The client key is not authorized: run `doctor.py authorize` ([SERVER-SETUP.md](SERVER-SETUP.md#6-authorize-the-clients-key))                           |
| `Host key verification failed`                                                       | The server's host key differs from the pinned **Server key**. If the server was reinstalled, import a new pairing code; otherwise stop and investigate |
| `channel 0: open failed: administratively prohibited`                                | The key's `permitopen` does not allow this port. Re-run `doctor.py authorize` after changing ports                                                     |

## Common problems

### End recording without the keyboard

Click the microphone on the left of the overlay to finish the current recording
and transcribe/paste it normally. It remains visible for the entire recording,
including microphone startup, in both Live and Minimal overlays. This does not
activate the overlay or change the paste target. The **X** still cancels and
discards the take; it is not the finish button.

### You switch applications while Handy is transcribing

Handy remembers the window and focused input when recording starts. If you move
to another window or clearly switch inputs before completion, it will not type
into the new foreground application. The finished text remains in History, and
the overlay offers **Insert at Original** for ten minutes. Handy publishes it to
the clipboard only when the clipboard has not changed since the recording
started; a newer user copy always wins.
That action restores the original window and focus, pastes there using your
paste method and trailing-space preference, and intentionally does not send
auto-submit Enter. If the original window is closed or its input can no longer
be verified, Handy keeps the full text in History and reports that without
overwriting a newer clipboard copy.

Starting another recording or dismissing the prompt removes the insert button;
it does not remove the History entry.

On Windows, clipboard paste delivery is now receipt-sequenced by default. A
clipboard read alone is not treated as proof that the intended input consumed the text.
Handy additionally checks that the original input's UIA text/value changed to
include the new transcript. If that application exposes no verifiable text, or
the paste cannot be confirmed within the bounded wait, Handy leaves the text on
the clipboard and reports the uncertainty instead of restoring stale clipboard
contents. This deliberately favors recoverability over assuming that a
background clipboard reader was the target.

Incremental streaming uses one paste configuration for the whole recording:
changing paste settings affects the next dictation, not half of the current one.
When **Copy to clipboard** is enabled, streaming waits for final text and uses
one final paste so the clipboard contains the complete transcript, not the last
fragment or a lone trailing space.

If WAV persistence fails, Handy still creates a text-only History entry. Audio
playback, retranscription, and the player are omitted for that entry.

The microphone button is disabled after a stop request and disappears when
processing starts. Repeated or late clicks never start another recording. If the
request fails, an inline message is shown and the microphone can be clicked again.

### Stopped dictation keeps showing "Transcribing..."

Use the overlay's **Copy** button to rescue all committed and tentative text, including
text above the visible scroll area. Copy works while recording, finalizing, polishing,
or displaying an error, without activating the overlay or changing the paste target.
A copy failure is shown inline and can be retried. Preview text is provisional, not
a verified final transcript.

Remote streaming failures are reported instead of automatically submitting the same
audio to the same server again. The one compatibility exception is a server's explicit
"models did not load in time" response: Handy attempts the already-saved whole recording
in batch, because the first load remains in progress. If that batch request receives
the same error, it is retried once. Other error overlays retain their transcript until
you dismiss them or start another dictation, and the saved audio remains in History for retry.

The server bounds each GPU/NPU inference call (at least 45 seconds, or three times the
audio duration). Model loading has a separate 360-second process watchdog, while the
client combines the advertised cold-load wait with the audio-sized finalization/run
budget. A stalled native call logs its thread stacks and exits with code `4`; a stalled
model load exits with code `3`. The installed server supervisor restarts the process.
A server run directly in a console must be restarted manually. This releases stuck
native state rather than leaving subsequent requests waiting behind it. Check both
server and supervisor logs; repeated stalls require investigating the device/driver.
CPU server inference keeps a larger budget (at least five minutes or 20 times the audio
duration) so an intentionally selected slow CPU is not mistaken for a stuck accelerator.

| Symptom                                              | Check                                                                                                                            |
| ---------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| First word missing                                   | Wait for the ready cue (mic glyph with expanding ring) before speaking                                                           |
| "Waking the server's models…" after an idle unload   | Expected; nothing you said is lost. The final model becomes ready before the optional NPU preview when NPU loading is slow       |
| Text arrives slowly (several seconds)                | `doctor.py` shows the device; `final_device = "CPU"` is 2–4× slower. Check GPU drivers                                           |
| No live preview                                      | `preview_interval_s` is `0` or `preview_max_s` is exceeded; see [CONFIGURATION.md](CONFIGURATION.md#streaming-parameters-stream) |
| A name is always wrong                               | Add it to `hotwords` or report it with the [feedback tool](FEEDBACK.md)                                                          |
| Overlay not at the caret                             | Some apps expose no caret; in Remote Desktop see [RDP.md](RDP.md)                                                                |
| Server stops after the PC sleeps                     | The task's watchdog restarts it within 5 minutes; `restart_server.ps1` restarts it now                                           |
| Remote recognition is on but Handy uses local models | Client log line `remote recognition is on, but no ssh was found`                                                                 |

## Run the server in a console

To see every message directly, stop the task and run the server by hand (see
[SERVER-SETUP.md](SERVER-SETUP.md)):

```powershell
Disable-ScheduledTask -TaskName HandyRemote-Server
Get-CimInstance Win32_Process -Filter "Name='python.exe'" | Where-Object CommandLine -like '*asr_server.py*' | ForEach-Object { Stop-Process -Id $_.ProcessId }
& "$env:LOCALAPPDATA\handy-remote-server\.venv\Scripts\python.exe" C:\handy-remote\server\asr_server.py
# Ctrl+C when done, then:
Enable-ScheduledTask -TaskName HandyRemote-Server
```

## Reporting a bug

Open an issue on [GitHub](https://github.com/MusingZone/handy-remote/issues) with the `doctor.py`
output and the relevant log lines. Remove host names, user names and transcript text first. Security
problems: see [SECURITY.md](../../SECURITY.md).
