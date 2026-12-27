# Using Talk Native

Open the app and enter the server address, including any installation subfolder. Approve access in your browser. The desktop saves accounts through your system credential store by default.

For a temporary session, run `nextcloud-talk-native --session-only`. The app forgets the account and local preferences on exit. Both modes send real messages and read receipts and can change server settings. Revoke the temporary app password in Nextcloud security settings when finished.

## Navigation

- Press F1 or choose **Settings → Shortcuts** to see the keyboard controls.
  Page Up, Page Down, Home and End scroll the list in a small window.
- Click your name or avatar at the bottom left to switch accounts or open
  **Add or manage accounts**. Initials appear when no photo is available.
- Ctrl++ and Ctrl+− change zoom. Ctrl+0 resets it. Settings accepts 60–200%.
- Ctrl+K searches conversations. Use Up/Down and Enter to open a result.
  Ctrl+PageUp/PageDown switches between filtered conversations. Add Shift
  for unread rooms only. The filter stays in place as you switch chats.
- When you reopen a recent chat, Talk shows messages from memory while
  it checks for updates. Sensitive chats and chats with expiring messages
  stay out of this cache.
- In a conversation, Ctrl+F finds loaded messages as you type. Use Down
  and Enter to jump to a match. To include older messages, choose
  **Search server** or press Enter with no result selected.
  From Home, Ctrl+F focuses the conversation list search.
- Ctrl+L focuses the draft and Ctrl+, opens settings.
- Choose **New conversation** to search the account directory. Select a person by name
  and ID, enter an exact ID, or create a private or public group. Group
  moderators can also search by name under **Details → Invite participant**
  and confirm the person and conversation before sending the invitation.
- Right-click a conversation or use its ⋯ button on hover to manage it
  without leaving the current chat. Ctrl+M opens the same actions for the active room.
- Use Up/Down and Enter to choose an action. Tab moves focus to a control
  and clears the highlighted choice. Escape dismisses one layer at a time.

## Messages

- Type @ followed by a name for suggestions. Choose with arrows and Enter/Tab.
- Ctrl+B and Ctrl+I toggle bold and italic on a selection. With no selection
  they place the caret between formatting marks.
- Look for **Draft** on Home or in the conversation list to resume writing.
  Drafts live in memory. Sensitive conversations and chats with expiring
  messages hide this indicator.
- Incoming messages leave you in place while you read older posts. Choose
  **New messages ↓** to catch up. Sending a message brings it into view.
- Click a web link to check its destination, then choose **Open in browser**
  or **Copy link address**.
- Hover over a message to react, reply or edit. Right-click for more actions.
  Click a quote for context or a reaction to toggle it.
- Use **+** for attachments and polls. Select a poll option, then submit
  your vote separately. Use **⋯** beside the draft for silent or scheduled
  delivery. Available actions depend on the server and your permissions.
- On Linux, drag one local file into an open chat. Talk highlights the
  destination. Check the account, chat and file path before choosing
  **Send**, or press Escape to cancel.

## Photos and video

- Click a photo to enlarge it. **100%** shows the preview at actual size.
  Drag or use arrow keys to pan. Space switches between actual size and fit.
- Use Space to pause or resume a video and Left/Right
  to skip five seconds. Escape closes the viewer.
- Clear **Load image previews automatically** in Settings to require a click.
  Sensitive conversations always require one. Choose **Retry** for failed
  image previews. Find earlier attachments in **Details → Shared**.

## Writing and reading messages

On Linux and Windows, focus the message box and press **Ctrl+V** to paste
a screenshot. Check the preview and conversation, then paste again to add
more images. With several images, use **×** on a preview to remove just
that image. Choose **Send** to share the rest or **Cancel** to discard
the whole batch. The text draft stays separate.
Talk sends images in order and stops if a transfer is not confirmed. You can
paste up to six images, 16 MiB per encoded PNG and 32 MiB total. Wayland
uses the compositor directly. X11 needs `xclip`.

Select text to show formatting controls above the editor. On Linux, select
a word and press **F7** or choose **Check spelling** for local suggestions.
This requires Hunspell and a dictionary for the current language. Only the
chosen correction changes the draft. Android uses the keyboard's spelling
and suggestion settings.

A single check means the message was sent. Blue double checks mean the
other person has read it, based on the server's receipt in a direct chat.
When receipts are unavailable, a single check cannot tell you whether
someone has read the message.

If Talk displays an unread chat automatically at startup, select it in
the chat list to start marking messages read. Keep the latest message in
view with the window focused for a second.

## Notifications and sounds

In saved sessions, **Show notifications** and **Play message sound** work
independently. Talk stays quiet for the open chat while you’re reading the
latest messages. If you scroll up or cover the chat with a dialog, new
messages can alert you again. Conversation mute and mention settings still apply.

During a call, message popups stay available and message sounds pause.
They resume when you leave. **Play ringing and hang-up sounds** controls
the incoming ring, the waiting tone when you place a call, and the short
descending tone when a joined call ends. If everyone else leaves, Talk
shows **Waiting for others to rejoin…** and plays the waiting tone for
up to 30 seconds. When an established media connection drops temporarily,
**Reconnecting…** indicates that the call is still open. Leaving the call
stops it without redialing.

On Linux, if you hear a message but see no popup, check **Show notifications**
and your desktop’s notification settings for Talk Native. The desktop
decides whether to display a banner.

## Local diagnostics

Saved sessions and autostart write a private activity log. Windows uses
`%LOCALAPPDATA%\NextcloudTalkNative\logs\desktop.log`. Android keeps the log
under `files/talk/logs` inside the application sandbox. On Linux, follow it
across restarts and rotation with

```bash
tail -F "${XDG_STATE_HOME:-$HOME/.local/state}/nextcloud-talk-slint/desktop.log"
```

The log records UTC times, revision, request outcomes, connection and call
stages, numeric call quality summaries
and the Slint callback chain warning. It excludes names, messages,
server addresses, device identifiers, credentials and raw error text. Timing
can still reveal usage patterns. Review any excerpts before sharing them.
Diagnostics shows whether logging is active. Copy diagnostics copies only
the summary. The log keeps one previous file, up to 512 KiB each. A busy
writer may drop events. Only one running instance writes to the directory.
Launch with `TALK_LOG=off` to disable logging. Temporary sessions never write it.
