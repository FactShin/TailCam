// Microphones, cameras and the words for when they are refused.

export class MediaError extends Error {}

const IPHONE = /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
const ANDROID = /Android/.test(navigator.userAgent);
export const PHONE = IPHONE || ANDROID;

const where = IPHONE ? "Tap the menu beside the web address, then Website Settings, and choose Allow."
  : ANDROID ? 'Tap the icon beside the web address, then Permissions.'
  : 'Use the icon beside the web address.';

const audioRules = (id) => ({
  echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: { ideal: 1 },
  ...(id && { deviceId: { exact: id } }),
});
// Phones turn a landscape request upright by themselves. 15 frames a second is plenty: the model
// looks at samples, and more only drains the battery.
const videoRules = (facing) => ({
  facingMode: { ideal: facing }, width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 15 },
});

export function check() {
  if (!window.isSecureContext) throw new MediaError('Your browser only allows a microphone on a secure page. Open the https:// link from your computer.');
  if (!navigator.mediaDevices?.getUserMedia || !window.RTCPeerConnection) {
    throw new MediaError(`This browser can't use the microphone for calls. Open the link in ${IPHONE ? 'Safari' : 'Chrome'}.`);
  }
}

const ask = (rules) => navigator.mediaDevices.getUserMedia(rules);

/** Microphone and camera in one question. Goes on without a camera, never without a microphone. */
export async function openBoth(micId, facing) {
  check();
  let noCamera = '';
  try {
    const stream = await ask({ audio: audioRules(micId), video: videoRules(facing) });
    return { mic: stream.getAudioTracks()[0], camera: stream.getVideoTracks()[0], noCamera };
  } catch (e) {
    if (micId && e.name === 'OverconstrainedError') return openBoth(null, facing); // that microphone has gone
    noCamera = cameraWords(e);
  }
  return { mic: await openMic(micId), camera: null, noCamera };
}

export async function openMic(id) {
  try {
    return (await ask({ audio: audioRules(id) })).getAudioTracks()[0];
  } catch (e) {
    // The remembered microphone may be switched off or out of range. Any other will do.
    if (id && e.name !== 'NotAllowedError') return openMic(null);
    throw new MediaError(
      e.name === 'NotAllowedError' ? `Jarvis can't hear you until you allow the microphone. ${where}`
      : e.name === 'NotFoundError' ? 'No microphone found. Connect your glasses by Bluetooth, or plug one in.'
      : 'Another app is using the microphone. Close it, then try again.');
  }
}

export async function openCamera(facing) {
  try {
    return (await ask({ video: videoRules(facing) })).getVideoTracks()[0];
  } catch (e) {
    throw new MediaError(cameraWords(e));
  }
}

function cameraWords(e) {
  if (e.name === 'NotAllowedError') return `The camera is blocked, so Jarvis can only hear you. ${where}`;
  if (e.name === 'NotFoundError') return 'No camera found. Jarvis can still hear you.';
  return 'Another app is using the camera. Jarvis can still hear you.';
}

/** Microphones with names. Browsers give no names until the first yes to the microphone. */
export async function listMics() {
  const all = await navigator.mediaDevices?.enumerateDevices?.().catch(() => []) ?? [];
  const seen = new Set();
  return all.filter((d) => {
    if (d.kind !== 'audioinput' || !d.label || d.deviceId === 'communications') return false;
    // Desktop Chrome lists the default microphone twice, once as "Default - <its name>".
    if (d.deviceId === 'default' && /^default - /i.test(d.label)) return false;
    if (seen.has(d.label)) return false;
    seen.add(d.label);
    return true;
  });
}

export async function cameraCount() {
  const all = await navigator.mediaDevices?.enumerateDevices?.().catch(() => []) ?? [];
  return all.filter((d) => d.kind === 'videoinput').length;
}

/** How much a microphone's name sounds like something worn on the head. 0 means not at all. */
export function worn(label = '') {
  if (/earpiece/i.test(label)) return 0; // Android's name for the phone's own ear speaker
  if (/ray-?ban|oakley|\bmeta\b|glasses/i.test(label)) return 3;
  if (/bluetooth|hands-?free|airpods/i.test(label)) return 2;
  return /headset|headphone|earphone|buds/i.test(label) ? 1 : 0;
}

export function bestMic(mics) {
  return mics.reduce((best, m) => (worn(m.label) > worn(best?.label) ? m : best), null);
}

export const micName = (label) => (!label || /^default$/i.test(label) ? "this device's own" : label.replace(/^default - /i, ''));
