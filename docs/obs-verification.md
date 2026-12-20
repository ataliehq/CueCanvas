# OBS release candidate checks

Record the CueCanvas build, OS, OBS version, browser plug-in version, stage
dimensions and the result of each check. Keep tokens and passwords out of
the report. Use a disposable collection and profile with streaming and
recording stopped.

1. Connect to the local authenticated OBS WebSocket server. Verify an empty
   scene and source selection reports missing resources. Apply the setup.
   Check the new scene contains one Browser Source at the stage dimensions.
2. Select that scene in OBS. Wait for the overlay to connect, then verify
   again. Check the URL, CSS, shutdown and refresh settings. Apply twice and
   check there is still one item.
3. Preview a known cue. Confirm Program stays unchanged until Take. Check
   text, transparency, image placement and clipping in OBS against Preview.
   Match the rendered revision to the committed Program revision.
4. Hide the source. Verify the visibility warning and check Apply leaves
   the item hidden. Show it again and confirm the warning clears.
5. Change the width in OBS. Verify the mismatch, then Apply and confirm the
   dimensions recover. Repeat with the height.
6. Switch away and back, then refresh the Browser Source. Confirm Program
   returns without another Take. Open and close a second overlay client.
   Confirm the original output stays connected.
7. Try a different scene without the source and a same-name non-browser
   input. Verify Apply refuses to overwrite either. Check that closing the
   last overlay reports disconnection and blocks Take.

A rendered acknowledgement confirms the page processed the revision.
Visual checks in OBS are still required for release sign-off.
