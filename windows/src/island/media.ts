// "Media" → the page (src-tauri/src/media.rs): the report goes into core/media.ts and the card
// follows it. No sound, no reveal — a song is not news — but a new video or song playing makes the
// Media Mochi the main one (Arthur, 30/11/2026), unless another Mochi is pinned.

import { Bridge, onEvent } from "../core/bridge";
import { MEDIA_ID, Media, applyMedia, type MediaState } from "../core/media";
import { State } from "../core/state";

const trackKey = (s: MediaState) => (s.present && s.title ? `${s.app}|${s.title}|${s.artist}` : "");

export function registerMediaHandlers() {
  void onEvent<MediaState>("media-state", (s) => {
    const before = trackKey(Media.state);
    applyMedia(s);
    const now = trackKey(s);
    if (s.playing && now && now !== before) State.claimFocus(MEDIA_ID, false);
    State.notify();
  });
  void Bridge.mediaState()
    .then((s) => {
      if (s) {
        applyMedia(s);
        State.notify();
      }
    })
    .catch(() => {});
}
