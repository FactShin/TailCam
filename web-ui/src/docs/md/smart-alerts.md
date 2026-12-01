# Smart alerts and people

A camera that alerts on every shadow gets muted within a week. Smart alerts
make an alert mean something: the local model looks at the movement first,
your phone hears about it only when it is real, and the alert says **who** it
is and **what they are doing**.

Everything here runs on your own machines. It is off until you switch it on,
and a node with it off behaves exactly as before.

## What happens to a moment of movement

1. **Motion starts.** The clip starts recording straight away, as always.
2. **Confirm.** Up to eight frames from the next two seconds go through the
   detector. As soon as two of them show something you watch for (a person,
   unless you say otherwise) the event is *confirmed*, and the clearest frame
   is kept. If none do, the event is logged as *unconfirmed* and no alert is
   sent.
3. **Who.** Faces in that frame are compared with the people you enrolled.
4. **Alert.** Your phone gets "Alex · Front door" with the picture attached,
   about a second after the movement began.
5. **What.** Four frames spread over the next few seconds go to your vision
   model, which answers with one sentence: "walking down the hallway towards
   the door". The event is updated and, if you want it, a second alert carries
   the sentence.
6. **Stored.** The clip and the full-size picture go wherever your storage
   policy says, which can be another computer.

## Switch it on

**Settings → Smart alerts.** One switch. Then, if you like:

| Setting | What it does |
| --- | --- |
| Watch for | What counts as worth an alert: `person`, or `person, car, dog`. Blank means anything the model can name. |
| How sure it must be | The confidence a sighting needs. Raise it if shadows get through; lower it if real people are missed. |
| Frames that must show it | Two is a good balance. One alerts faster and is fooled more often. |
| Alert only when confirmed | On: unconfirmed motion is logged without an alert. Off: every event still alerts, and the alert says whether it was confirmed. |
| Say who it is | Recognise the people you enrol (below). |
| Say what they are doing | Ask your vision model for a sentence about each confirmed event. |

**AI Studio** shows the three steps (confirm, who, what) with the state of
each and, when one is not working, what it is waiting for.

### Camera by camera

Every camera follows the node's switch and watch list until you give it its
own, on the camera's page under **Smart alerts**. A driveway camera can alert
for `person, car` while the hallway alerts only for `person`; a camera pointed
at the dog's bed can be left out altogether, or be the only one switched on.
The small *default* mark means the camera is following the node; the arrow
beside a value you changed hands it back.

### What does the looking

Whatever your node already uses for detection: your own trained model if one
is active, a detection node if this node is pointed at one, otherwise the
built-in detector. A small device such as a Raspberry Pi takes several seconds
to confirm by itself; point it at a bigger node (camera settings → Detection)
and it confirms in about a second.

If only a vision model is set up (no detector), it is asked instead. It
answers in seconds rather than milliseconds, so one sighting is taken as
enough.

If nothing on the node can look at a frame, events are not judged at all and
every one alerts, so you are never left without alerts by a broken setup.

## Alerts on your phone

**Settings → Phone alerts** uses [ntfy](https://ntfy.sh), a free app for iOS
and Android.

1. Install the ntfy app.
2. In Settings, press **Suggest one** to get a topic name nobody could guess,
   and **Save**. Anyone who knows a topic's name can read it, so treat it like
   a password.
3. In the app, subscribe to that topic. (Using your own ntfy server? Put its
   address in **Server** and subscribe to it there.)
4. Press **Send test**.

Each alert carries the picture, is marked high priority for warnings, and
opens the Events page when tapped. Notifications must be switched on
(Settings → Notifications), and the same filters and per-camera cooldown
apply to the phone as to Discord, Telegram and webhooks. Those channels keep
working and now get the clearest frame rather than the first one.

## People

The **People** screen is where the node learns faces.

- **Add a person**, then **Add photos**: two or three where the face is clear
  and looking roughly at the camera. Photos from the same cameras, in the
  same light, work best.
- Or let the cameras do it: a face nobody is enrolled for appears under
  **Who is this?** Pick a name, or choose *Someone new*. Every face you name
  makes the next match surer.
- **Try a photo** shows who the node recognises in any picture, and keeps
  nothing.
- **Forget** deletes a person's name and every face kept for them.

What to expect:

- It needs a face at least about 30 pixels wide, reasonably frontal. A camera
  looking down at the tops of heads will say "Unknown person" a lot. Mounting
  it at face height near a doorway helps more than any setting.
- It recognises faces only. It does not guess who someone is from behind, or
  from their clothes.
- Faces nobody names are deleted after seven days.
- The first use downloads two small face models (about 37 MB) and checks them
  against pinned checksums. After that it works with no internet.
- One node in a fleet holds the people: the one that does the analysis. Other
  nodes send it their event frames to ask who is in them.

Faces, names and pictures never leave your machines.

A face is personal in a way a motion clip is not. Enrol the people who live
or work with you with their say-so, and if your cameras see visitors, staff
or a shared space, check what the rules where you live ask of you before
switching recognition on: some places require notice or consent. Leaving it
off costs nothing else: confirmed alerts and the sentence about what is
happening work without it.

## What they are doing

Needs a vision model: set one up in **AI Studio** (Ollama on this or another
machine, or any OpenAI-compatible endpoint), then switch on **Say what they
are doing**.

The model is shown four frames in order and asked for one sentence about what
the person is doing and where. It is told not to say who anyone is: names
come only from faces you enrolled, never from a model's guess.

The sentence is as good as the model. A small one such as `moondream` gives
"a person walking in a room"; a larger vision model gives useful detail. To
compare models on something that really happened, press **Describe** on an
event in the Events list.

## On the Events page

Each event now shows whether it was confirmed, how sure the model was, who was
recognised, and the sentence. Click the thumbnail for the full-size picture.

## Where the picture is kept

- With a **storage policy** (Storage → Policy), the full-size picture is an
  artifact placed like any other, on whichever computer the policy names, and
  it waits in a queue if that computer is down.
- On a node with the **storage role** and no policy, it is kept in that node's
  media folder and cleaned up by retention like everything else there.
- A camera-only node with neither keeps the clip arrangement it had and does
  not keep the picture. The alert still carries it.
