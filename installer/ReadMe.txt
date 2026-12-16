MeetRec
=======

Records a Google Meet call on your PC: the picture, everything you hear, and
your microphone, saved as one video file. It can also record sound only.

Needs 64-bit Windows 10 (version 1903 or later) or Windows 11.


How to record a call
--------------------

1. Join the call in your browser. If you can, put the call in its own browser
   window, with the Meet tab in front.
2. Open MeetRec from the Start menu.
3. Press "Start recording".
4. Press "Stop and save" when you are done.

MeetRec finds the Meet window by itself. If no Meet window is open, it records
the whole screen instead, and says so before you start.

The recording follows you. While you are in the call, it shows the Meet
window. When you switch to another window, for example to present a website
or a document, it shows your whole screen, and it goes back to the Meet
window when you return to the call. Remember that anything you bring to the
front is recorded. If you want the recording to stay on the call whatever
else you do, choose "Google Meet window only" under "What to record".

Recordings are saved in your Videos folder, in a folder called MeetRec. After
saving, "Play" opens the recording and "Show in folder" takes you to the file.


Sound only
----------

Under "What to record", choose "Sound only - no video". You get an audio file
(.m4a) instead of a video. Nothing on your screen is recorded.


Tips
----

- If you record one window only, keep that window visible. If it is minimized
  or fully hidden behind another window, the browser stops drawing it and the
  recording shows a frozen picture. It can sit on a second screen.

- Wear headphones if you can. With speakers, your microphone also hears the
  other people, and they come out twice in the recording. If you must use
  speakers, tick "Reduce speaker echo".

- "Clean up my voice" removes background noise from your microphone and evens
  out its volume. It is on by default.

- You can pause and resume. The paused part is left out of the recording.

- Closing the Meet window ends the recording and saves it.

- If the PC crashes or loses power while recording, the recording is not lost:
  everything up to the last second still plays.

- A one-hour call takes roughly 1 to 1.4 GB as video, or about 70 MB as sound
  only.


Please ask first
----------------

Tell the people in the call that you are recording. In many places, recording
a call without the agreement of everyone in it is against the law.


Removing MeetRec
----------------

Windows Settings > Apps > Installed apps > MeetRec > Uninstall.
Your recordings are not deleted.


For the command line
--------------------

The installation folder also contains meetrec.exe, the same recorder for
scripts and the command line. Run "meetrec --help" to see what it can do.


MeetRec is built on open-source software. See THIRD-PARTY-NOTICES.txt for the
components and their licences.
