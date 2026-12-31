# Home Assistant and HomeKit

TailCam works with **Home Assistant** and with Apple's **Home** app. Both are part
of TailCam and on from the start. There is nothing extra to install.

| You want | Use |
| --- | --- |
| Your cameras in Home Assistant | **Connect**, in Settings → Integrations |
| Your cameras on an iPhone, iPad or Mac | **HomeKit**, by scanning a code |
| Both | Both. Use Connect for Home Assistant and HomeKit for the Home app. |

HomeKit pairs with **one home at a time**. That is why Home Assistant gets its own
connection, which also gives it live video.

## Home Assistant

TailCam looks for Home Assistant on your network by itself. When it finds one, the
Cameras page and **Settings → Integrations** say so.

### Connect

1. Open **Settings → Integrations** and press **Connect**.
2. Home Assistant opens. Sign in with an **administrator** account and approve
   TailCam.
3. You come back to TailCam, and your cameras are added.

Do this on the same network as Home Assistant. Its page shows a yellow notice with
the address of your TailCam. That is expected. Home Assistant only lets TailCam add
something after you approve it, so this one step can't be skipped.

### What you get

For each camera on this computer:

- a **camera** with live video
- a **motion** sensor, with what was seen and how sure TailCam is
- an **online** sensor

The motion sensor says "Unknown" until you switch on
[motion detection](motion-detection) for that camera.

Cameras you plug in later are added by themselves. If you delete one of these
cameras in Home Assistant, TailCam leaves it out until you press **Add again**.

If you have several TailCam computers, connect each one from its own dashboard.

### How the video gets there

TailCam tries three ways and lets Home Assistant pick the first one it can open:

1. straight from this computer, when Home Assistant runs on it too
2. over [Tailscale](tailscale), when Home Assistant is on your tailnet
3. over your local network, on port **8089**

The third way is a small extra door that opens only when it is needed. It shows
the live picture and nothing else. It needs a long password, which TailCam gives to
Home Assistant for you, and it only answers devices on your own network. The video
is not encrypted on that way. Over Tailscale it is.

### When it isn't found

- Press **Search harder**. TailCam then tries every address on your local network.
- Or type the address yourself, for example `homeassistant.local:8123`.

From the terminal:

```bash
tailcam homeassistant              # how it is doing
tailcam homeassistant find --deep  # search harder
tailcam homeassistant connect      # approve it
```

### Disconnect

**Disconnect** gives the approval back. You choose whether the cameras and sensors
TailCam added are removed too. If you leave them, the cameras keep showing live
video in Home Assistant. Nothing else in Home Assistant is touched.

## Apple HomeKit

### Add your cameras

1. On your iPhone, open **Home**, tap **+**, then **Add Accessory**.
2. Scan the code in **Settings → Integrations**.

Can't scan it? Tap **More options**, pick your TailCam, and type the setup code
shown next to it.

The iPhone must be on the **same local network** as TailCam while you do this.
After that, a HomePod or Apple TV lets you watch from anywhere.

### In the Home app

Each camera shows live video and a snapshot, and has a motion sensor, so the Home
app can notify you. The sensor works once you switch on
[motion detection](motion-detection) for that camera.

### Change it

Open **Name, cameras and pairing** on the HomeKit card to rename the bridge or
choose which cameras it shows. **Reset pairing** forgets the home it is paired
with. Remove the bridge in the Home app too, then add it again.

Don't want HomeKit? Switch it off on the card. It stays off, also after updates.

### HomeKit in Home Assistant

A HomeKit bridge that isn't paired yet also shows up in Home Assistant under
**Discovered**. That gives you snapshots and sensors, but no live video, and the
Home app can't pair with it anymore. Use **Connect** instead, and only fall back on
this if Connect doesn't work for you.

## The firewall

HomeKit and the local video port only work if this computer's firewall lets your
own network in. The installers take care of it. To do it again:

```bash
tailcam network-setup           # open what is needed
tailcam network-setup --check   # only look
tailcam network-setup --remove  # close it again
```

It opens the HomeKit port (51826), the video port (8089), and UDP 5353, which is how
devices find each other.

## Advanced

You need none of this if you use **Connect**. Doing both adds things twice. Open
**Advanced** on the Home Assistant card for these.

### Add cameras by hand

Each camera has a stream and a snapshot address for Home Assistant's **MJPEG IP
Camera**. **Copy configuration.yaml** gives you all of them at once:

```yaml
camera:
  - platform: mjpeg
    name: "Front Door (TailCam)"
    mjpeg_url: https://<host>.<tailnet>.ts.net:8443/stream/<camera-id>.mjpg
    still_image_url: https://<host>.<tailnet>.ts.net:8443/stream/<camera-id>/snapshot.jpg
```

Home Assistant must be able to open these addresses, so it usually has to be on
your tailnet.

### Your own MQTT broker

Switch on **Your own MQTT broker**, fill in the broker that Home Assistant uses, and
press **Save MQTT**. Home Assistant then shows a **Motion** and an **Online** sensor
for each camera, under one **TailCam** device.

## Troubleshooting

| What you see | What to do |
| --- | --- |
| Home Assistant isn't found | Press **Search harder**, or type its address. |
| "Sign in with an administrator account" | Press **Connect** again and use an administrator account. |
| A camera says "Not added yet" | Home Assistant could not open the video. Run `tailcam network-setup`, then press **Try now**. |
| "Home Assistant seems to have a new address" | If you or your router changed it, press **Connect** next to the new address and approve TailCam again. Your cameras stay as they are. |
| "Needs approval" | The approval was removed in Home Assistant. Press **Connect again**. |
| TailCam isn't under More options on the iPhone | Use the same Wi-Fi, and run `tailcam network-setup`. |
| "ffmpeg missing" | Install `ffmpeg` on the TailCam computer. Snapshots work without it. |
| The Home app says the accessory is already added | It is paired with another home. Press **Reset pairing**. |
| TailCam runs in Docker | Other devices can't see it there. See [Running in Docker](docker). |

`tailcam doctor` checks all of this from the terminal.
