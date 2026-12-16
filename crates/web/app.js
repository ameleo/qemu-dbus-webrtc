// SPDX-License-Identifier: MPL-2.0

"use strict";
const video = document.getElementById("video");
const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------------------------------------
// The page's words, in the browser's language when the page has it, English otherwise.
const WORDS = {
  en: {
    console: "Console",
    sessionControls: "Session controls",
    hideControls: "Hide session controls",
    controls: {
      mic: "Mic", cam: "Camera", screens: "Monitors",
      fullscreen: "Full screen", control: "Control", cad: "Ctrl+Alt+Del",
      details: "Details", "reset-vm": "Hard reset", leave: "Disconnect",
    },
    windowed: "Exit full screen",
    closeDetails: "Close connection details",
    backToDesktops: "Back to desktops",
    connecting: "Connecting…",
    connectingTo: "Connecting to the virtual machine.",
    signIn: "Sign in",
    signInText: "This virtual machine asks for an account.",
    user: "User",
    password: "Password",
    wrongPassword: "Wrong user or password.",
    expired: "Your sign-in has expired: sign in again.",
    revokedTitle: "Access withdrawn",
    revokedText: "Your access to this computer was withdrawn.",
    reconnecting: "Connection lost",
    reconnectingIn: (s, n, max) => `Trying again in ${s} s (attempt ${n} of ${max}).`,
    retryNow: "Try now",
    reconnect: "Reconnect",
    takeBack: "Take the session back",
    lostTitle: "Disconnected",
    lostText: "The connection to the server was lost.",
    serverFailed: "The session failed on the server.",
    serverStopped: "The server stopped.",
    endedTitle: "Session ended",
    endedText: "The session ended.",
    leftText: "You left the session.",
    takenOverTitle: "Session taken over",
    takenOverText: "The session was opened from another place.",
    errorTitle: "Cannot connect",
    watching: "View only",
    waitingTitle: "Waiting for the user",
    waitingText: "The user of this virtual machine is asked, on their screen, whether you may watch it.",
    consentStoppedTitle: "Watching stopped",
    consentStoppedText: "The user of the virtual machine stopped being watched.",
    controlAsk: "Ask the user for control",
    controlGiveBack: "Give control back",
    controlAsking: "The user is asked whether you may control their session.",
    controlGranted: "You have control: your keyboard and mouse act in the virtual machine.",
    controlRefused: "The user did not give you control.",
    controlEnded: "You no longer have control.",
    micOff: "Microphone: off. Click to let the guest use it.",
    micReady: "Microphone: allowed. It opens when an application of the guest records.",
    micOn: "Microphone: in use by the guest. Click to stop.",
    micBlocked: "The browser blocks the microphone for this site.",
    micHttps: "The microphone needs a secure (HTTPS) connection.",
    micError: (m) => `Microphone: ${m}`,
    camOff: "Camera: off. Click to show it in the guest.",
    camShown: "Camera: shown in the guest. Click to remove it.",
    camLive: "Camera: in use by the guest. Click to remove it.",
    camNotShown: (m) => `The guest cannot show the camera: ${m}`,
    camNone: (m) => `No camera: ${m}`,
    screensStart: "All monitors: one screen of the guest on each monitor.",
    screensStop: "Back to one monitor",
    screensOpen: (n) => `Click to open screen ${n}.`,
    screensAgain: "Click again to go full screen on all monitors.",
    screensOne: "This computer has one monitor.",
    screensUnavailable: (m) => `The monitors are not available: ${m}`,
    screenTitle: (name, n) => `${name}: screen ${n}`,
    fullScreen: "Full screen",
    fullScreenExit: "Exit full screen",
    fullScreenHold: "Hold Esc to exit full screen.",
    cad: "Send Ctrl+Alt+Del",
    cadSent: "Ctrl+Alt+Del sent.",
    details: "Connection details",
    leave: "Disconnect",
    cancel: "Cancel",
    reset: "Reset the VM",
    resetTitle: "Reset the VM?",
    resetText: "It restarts at once, as with its reset button: what was not saved is lost. A VM that still answers restarts from its own menu.",
    resetDone: "The VM was reset.",
    resetFailed: (m) => `The VM could not be reset: ${m}`,
    hint: "Click the screen to use the guest's mouse; Esc gives it back.",
    dropHere: "Drop to copy into the virtual machine",
    filesReady: (n) => `${n} ${n === 1 ? "file" : "files"} ready: paste in the virtual machine (Ctrl+V).`,
    filesNone: "Nothing to copy: no file in what was dropped.",
    info: {
      waiting: "Waiting for video measurements…", measuring: "Measuring…",
      quality: "Connection quality", levels: { good: "Good", fair: "Fair", poor: "Poor" },
      causes: {
        losses: "data lost on the network", slowNetwork: "slow network",
        unsteadyNetwork: "unsteady network", slowDecoding: "this computer decodes slowly",
        busyServer: "busy server", lowBandwidth: "low bandwidth", stalled: "the picture is stalled",
      },
      responsiveness: "Responsiveness", picture: "Picture",
      pictureValue: (w, h, fps) => `${w} × ${h}, ${fps} frames/s`,
      bitrate: "Bitrate", bitrateValue: (now, of) => of ? `${now} Mbit/s of ${of} Mbit/s available` : `${now} Mbit/s`,
      video: "Video", byGpu: "decoded by the graphics card", byCpu: "decoded by the processor",
      sound: "Sound", smooth: "Smooth", someGaps: "A few dropouts", manyGaps: "Frequent dropouts",
      technical: "Technical details",
    },
    rows: {
      codec: "Codec", decoder: "Decoder", hardware: "hardware", size: "Resolution", fps: "Frame rate",
      bitrate: "Bitrate", estimate: "Bandwidth estimate", latency: "Latency", breakdown: "Of which",
      shownVideo: "Video of the screen shown",
      breakdownValue: (server, network, here) => `server ${server}, network ${network}, browser ${here}`,
      lost: "Lost", lostValue: (p, pli, f) => `packets ${p} · keyframe requests ${pli} · freezes ${f}`,
      jitter: "Jitter", sound: "Sound",
      browser: "In the browser",
      browserValue: (assembly, buffer, decode) => `receiving ${assembly}, buffer ${buffer}, decoding ${decode}`,
      soundValue: (jitter, concealed, buffer, lost) => `jitter ${jitter} ms, concealed ${concealed} %, buffer ${buffer} ms, lost ${lost}`,
      connection: "Connection",
    },
  },
  fr: {
    console: "Console",
    sessionControls: "Commandes de session",
    hideControls: "Masquer les commandes de session",
    controls: {
      mic: "Micro", cam: "Caméra", screens: "Écrans",
      fullscreen: "Plein écran", control: "Contrôle", cad: "Ctrl+Alt+Suppr",
      details: "Détails", "reset-vm": "Reset forcé", leave: "Quitter",
    },
    windowed: "Réduire",
    closeDetails: "Fermer les détails de la connexion",
    backToDesktops: "Retour aux bureaux",
    connecting: "Connexion…",
    connectingTo: "Connexion à la machine virtuelle.",
    signIn: "Connexion",
    signInText: "Cette machine virtuelle demande un compte.",
    user: "Utilisateur",
    password: "Mot de passe",
    wrongPassword: "Utilisateur ou mot de passe incorrect.",
    expired: "Votre connexion a expiré : identifiez-vous de nouveau.",
    revokedTitle: "Accès retiré",
    revokedText: "Votre accès à ce poste a été retiré.",
    reconnecting: "Connexion perdue",
    reconnectingIn: (s, n, max) => `Nouvelle tentative dans ${s} s (essai ${n} sur ${max}).`,
    retryNow: "Réessayer",
    reconnect: "Se reconnecter",
    takeBack: "Reprendre la session",
    lostTitle: "Déconnecté",
    lostText: "La connexion au serveur a été perdue.",
    serverFailed: "La session a échoué sur le serveur.",
    serverStopped: "Le serveur s'est arrêté.",
    endedTitle: "Session terminée",
    endedText: "La session est terminée.",
    leftText: "Vous avez quitté la session.",
    takenOverTitle: "Session reprise ailleurs",
    takenOverText: "La session a été ouverte depuis un autre poste.",
    errorTitle: "Connexion impossible",
    watching: "Observation",
    waitingTitle: "En attente de l'utilisateur",
    waitingText: "L'utilisateur de cette machine virtuelle doit accepter, sur son écran, que vous la regardiez.",
    consentStoppedTitle: "Observation arrêtée",
    consentStoppedText: "L'utilisateur de la machine virtuelle a arrêté l'observation.",
    controlAsk: "Demander la main à l'utilisateur",
    controlGiveBack: "Rendre la main",
    controlAsking: "L'utilisateur doit accepter que vous preniez la main.",
    controlGranted: "Vous avez la main : votre clavier et votre souris agissent dans la machine virtuelle.",
    controlRefused: "L'utilisateur ne vous a pas donné la main.",
    controlEnded: "Vous n'avez plus la main.",
    micOff: "Micro : coupé. Cliquez pour le confier à la machine.",
    micReady: "Micro : autorisé. Il s'ouvre quand une application de la machine enregistre.",
    micOn: "Micro : utilisé par la machine. Cliquez pour le couper.",
    micBlocked: "Le navigateur bloque le micro pour ce site.",
    micHttps: "Le micro demande une connexion sécurisée (HTTPS).",
    micError: (m) => `Micro : ${m}`,
    camOff: "Caméra : coupée. Cliquez pour la montrer à la machine.",
    camShown: "Caméra : présente dans la machine. Cliquez pour la retirer.",
    camLive: "Caméra : utilisée par la machine. Cliquez pour la retirer.",
    camNotShown: (m) => `La machine ne peut pas montrer la caméra : ${m}`,
    camNone: (m) => `Pas de caméra : ${m}`,
    screensStart: "Tous les écrans : un écran de la machine sur chaque moniteur.",
    screensStop: "Revenir à un seul écran",
    screensOpen: (n) => `Cliquez pour ouvrir l'écran ${n}.`,
    screensAgain: "Cliquez à nouveau pour passer en plein écran sur tous les moniteurs.",
    screensOne: "Cet ordinateur n'a qu'un moniteur.",
    screensUnavailable: (m) => `Les moniteurs ne sont pas disponibles : ${m}`,
    screenTitle: (name, n) => `${name} : écran ${n}`,
    fullScreen: "Plein écran",
    fullScreenExit: "Quitter le plein écran",
    fullScreenHold: "Maintenez Échap pour quitter le plein écran.",
    cad: "Envoyer Ctrl+Alt+Suppr",
    cadSent: "Ctrl+Alt+Suppr envoyé.",
    details: "Détails de la connexion",
    leave: "Se déconnecter",
    cancel: "Annuler",
    reset: "Réinitialiser la machine",
    resetTitle: "Réinitialiser la machine ?",
    resetText: "Elle redémarre immédiatement, comme avec son bouton de réinitialisation : ce qui n'est pas enregistré est perdu. Une machine qui répond encore redémarre depuis son propre menu.",
    resetDone: "La machine a été réinitialisée.",
    resetFailed: (m) => `La machine n'a pas pu être réinitialisée : ${m}`,
    hint: "Cliquez sur l'écran pour utiliser la souris de la machine ; Échap la rend.",
    dropHere: "Déposez pour copier dans la machine virtuelle",
    filesReady: (n) => `${n} ${n === 1 ? "fichier prêt" : "fichiers prêts"} : collez dans la machine virtuelle (Ctrl+V).`,
    filesNone: "Rien à copier : aucun fichier dans le dépôt.",
    info: {
      waiting: "En attente des mesures vidéo…", measuring: "Mesure en cours…",
      quality: "Qualité de la connexion", levels: { good: "Bonne", fair: "Moyenne", poor: "Faible" },
      causes: {
        losses: "pertes sur le réseau", slowNetwork: "réseau lent",
        unsteadyNetwork: "réseau irrégulier", slowDecoding: "décodage lent sur ce poste",
        busyServer: "serveur chargé", lowBandwidth: "bande passante faible", stalled: "image bloquée",
      },
      responsiveness: "Réactivité", picture: "Image",
      pictureValue: (w, h, fps) => `${w} × ${h}, ${fps} images/s`,
      bitrate: "Débit", bitrateValue: (now, of) => of ? `${now} Mbit/s sur ${of} Mbit/s disponibles` : `${now} Mbit/s`,
      video: "Vidéo", byGpu: "décodée par la carte graphique", byCpu: "décodée par le processeur",
      sound: "Son", smooth: "Fluide", someGaps: "Quelques coupures", manyGaps: "Coupures fréquentes",
      technical: "Détails techniques",
    },
    rows: {
      codec: "Codec", decoder: "Décodeur", hardware: "matériel", size: "Résolution", fps: "Images/s",
      bitrate: "Débit", estimate: "Bande passante estimée", latency: "Latence", breakdown: "Dont",
      shownVideo: "Vidéo de l'écran affiché",
      breakdownValue: (server, network, here) => `serveur ${server}, réseau ${network}, navigateur ${here}`,
      lost: "Pertes", lostValue: (p, pli, f) => `paquets ${p} · images clés demandées ${pli} · gels ${f}`,
      jitter: "Gigue", sound: "Son",
      browser: "Dans le navigateur",
      browserValue: (assembly, buffer, decode) => `réception ${assembly}, tampon ${buffer}, décodage ${decode}`,
      soundValue: (jitter, concealed, buffer, lost) => `gigue ${jitter} ms, masqué ${concealed} %, tampon ${buffer} ms, perdus ${lost}`,
      connection: "Connexion",
    },
  },
};
const lang = (navigator.languages || [navigator.language]).map((l) => l.slice(0, 2).toLowerCase())
  .find((l) => l in WORDS) || "en";
const T = WORDS[lang];
document.documentElement.lang = lang;
// A number with `digits` decimals, written as the language writes it.
const num = (v, digits = 1) => v.toLocaleString(lang, { minimumFractionDigits: digits, maximumFractionDigits: digits });

// What the page calls the VM: its name, once the server gave it.
let vmName = "";
function setName(name) {
  vmName = name;
  $("vm-name").textContent = name || T.console;
  document.title = name || T.console;
}
setName("");

// ---------------------------------------------------------------------------------------------
// The card over the screen: `icon` "spin" for a wait, or an icon path; `actions` buttons as
// [label, what to do, primary?]; `login` shows the sign-in form.
const ICONS = {
  lost: "M2 8.5a15 15 0 0 1 20 0M5.5 12a10 10 0 0 1 13 0M9 15.5a5 5 0 0 1 6 0M12 19h.01M3 3l18 18",
  ended: "M12 3v9M6.3 6.3a8 8 0 1 0 11.4 0",
  error: "M12 8v5M12 16h.01M10.3 3.9L2.4 17.5A2 2 0 0 0 4.1 20.5h15.8a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z",
  lock: "M7 11V7a5 5 0 0 1 10 0v4M5 11h14v10H5z",
  swap: "M7 7h13l-4-4M17 17H4l4 4",
  power: "M20 12a8 8 0 1 1-2.34-5.66M20 4v5h-5",
};
const card = {
  show({ icon = "spin", title = "", text = "", actions = [], login = false }) {
    $("overlay").hidden = false;
    // Nothing of the session's over the card: the toolbar up, the details closed.
    panel.toggle(false);
    bar.setExpanded(false);
    bar.el.inert = true;
    $("card-icon").className = icon === "spin" ? "spinner" : "";
    $("card-icon-path").setAttribute("d", icon === "spin" ? "" : ICONS[icon] || "");
    $("card-title").textContent = title;
    $("card-text").textContent = text;
    $("card").dataset.state = icon;
    $("card-portal-link").hidden = !fromPortal || icon === "power";
    $("login").hidden = !login;
    const box = $("card-actions");
    box.replaceChildren(...actions.map(([label, run, primary = true, danger = false]) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = (primary ? "primary" : "secondary") + (danger ? " danger" : "");
      b.textContent = label;
      b.addEventListener("click", run);
      return b;
    }));
    if (login) $("login-user").focus();
    else if (document.activeElement !== $("card-portal-link")) box.querySelector("button")?.focus();
  },
  hide() { $("overlay").hidden = true; bar.el.inert = false; },
  shown: () => !$("overlay").hidden,
};

// A short message at the bottom, for a few seconds.
const toast = {
  timer: null,
  show(text, ms = 3500) {
    const el = $("toast");
    el.textContent = text;
    el.hidden = false;
    el.classList.remove("fading");
    clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      el.classList.add("fading");
      this.timer = setTimeout(() => { el.hidden = true; }, 220);
    }, ms);
  },
};

// The toolbar hides after inactivity. Its handle is reachable at the top edge.
const bar = {
  el: $("bar"),
  timer: null,
  setExpanded(expanded) {
    clearTimeout(this.timer);
    this.el.classList.toggle("collapsed", !expanded);
    $("bar-body").inert = !expanded;
    $("bar-tab").setAttribute("aria-expanded", String(expanded));
    tip("bar-tab", expanded ? T.hideControls : T.sessionControls);
  },
  show(ms) {
    this.setExpanded(true);
    if (ms) this.timer = setTimeout(() => this.hide(), ms);
  },
  hide() {
    clearTimeout(this.timer);
    if (!$("panel").hidden || this.el.matches(":hover, :focus-within")) return;
    this.setExpanded(false);
  },
};
const barTab = $("bar-tab");
barTab.addEventListener("pointerenter", (event) => {
  if (event.pointerType === "touch" || !bar.el.classList.contains("collapsed")) return;
  if (!window.matchMedia("(hover: hover)").matches) return;
  clearTimeout(bar.timer);
  bar.timer = setTimeout(() => bar.show(), 200);
});
barTab.addEventListener("pointerleave", () => {
  if (bar.el.classList.contains("collapsed")) clearTimeout(bar.timer);
});
bar.el.addEventListener("pointerleave", () => { bar.timer = setTimeout(() => bar.hide(), 700); });
bar.el.addEventListener("focusout", () => { bar.timer = setTimeout(() => bar.hide(), 700); });
barTab.addEventListener("click", (event) => {
  const opening = bar.el.classList.contains("collapsed");
  if (!opening) panel.toggle(false);
  bar.setExpanded(opening);
  if (event.detail > 0) barTab.blur();
});
// Pointer users can return input directly to the guest. Keep keyboard focus for local controls.
for (const b of document.querySelectorAll("#bar-body button, #panel button")) {
  b.addEventListener("click", (event) => { if (event.detail > 0) b.blur(); });
}
// Tooltips.
const tip = (id, text) => { $(id).title = text; $(id).setAttribute("aria-label", text); };
tip("cad", T.cad);
tip("details", T.details);
tip("panel-close", T.closeDetails);
tip("reset-vm", T.resetTitle);
tip("fullscreen", T.fullScreen);
$("bar-label").textContent = T.sessionControls;
$("bar-body").setAttribute("aria-label", T.sessionControls);
const fromPortal = /^\/portal\/(?:desktop|vm)\//.test(location.pathname);
tip("leave", fromPortal ? T.backToDesktops : T.leave);
for (const [id, label] of Object.entries(T.controls)) {
  const text = document.createElement("span");
  text.className = "tool-label";
  text.textContent = label;
  $(id).append(text);
}
const toolbarBody = $("bar-body");
new ResizeObserver(() => {
  document.documentElement.style.setProperty("--session-toolbar-height", `${toolbarBody.offsetHeight}px`);
}).observe(toolbarBody);
$("card-portal-link").textContent = T.backToDesktops;
$("panel-title").textContent = T.details;
$("panel-waiting").textContent = T.info.waiting;
$("panel-tech-title").textContent = T.info.technical;
$("login-user-label").textContent = T.user;
$("login-password-label").textContent = T.password;
$("login-submit").textContent = T.signIn;
$("hint").textContent = T.hint;
$("drop-text").textContent = T.dropHere;
$("watching").textContent = T.watching;

// Protocol Buffers, just what the messages of crates/protocol/proto/qdw.proto need:
// varints and length-delimited fields (strings, nested messages).
const pb = {
  utf8: new TextEncoder(),
  text: new TextDecoder(),
  varint(out, n) {
    while (n > 0x7f) { out.push((n & 0x7f) | 0x80); n = Math.floor(n / 128); }
    out.push(n);
  },
  bytes(out, field, bytes) { pb.varint(out, (field << 3) | 2); pb.varint(out, bytes.length); for (const b of bytes) out.push(b); },
  string(out, field, s) { pb.bytes(out, field, pb.utf8.encode(s)); },
  uint(out, field, n) { pb.varint(out, field << 3); pb.varint(out, n); },
  // int32: a negative value is sent as its 64-bit two's complement.
  int(out, field, n) {
    pb.varint(out, field << 3);
    let v = BigInt.asUintN(64, BigInt(n));
    while (v > 0x7fn) { out.push(Number(v & 0x7fn) | 0x80); v >>= 7n; }
    out.push(Number(v));
  },
  message(build) { const out = []; build(out); return out; },
  // The numbers of a packed repeated field.
  varints(bytes) {
    const out = [];
    let i = 0;
    while (i < bytes.length) {
      let n = 0, shift = 1, b;
      do { b = bytes[i++]; n += (b & 0x7f) * shift; shift *= 128; } while (b & 0x80);
      out.push(n);
    }
    return out;
  },
  // The fields of a message: field number -> list of values (numbers, or byte arrays).
  parse(bytes) {
    const fields = new Map();
    let i = 0;
    // A negative int32 comes as its 64-bit two's complement, beyond what a double holds
    // exactly: from 2^63 up, the value is its low 32 bits, signed. No unsigned field here
    // reaches 2^63.
    const varint = () => {
      let n = 0, low = 0, shift = 1, bits = 0, b;
      do {
        b = bytes[i++];
        n += (b & 0x7f) * shift;
        if (bits < 32) low |= (b & 0x7f) << bits;
        shift *= 128;
        bits += 7;
      } while (b & 0x80);
      return n >= 2 ** 63 ? low | 0 : n;
    };
    while (i < bytes.length) {
      const key = varint(), field = Math.floor(key / 8), wire = key & 7;
      let value;
      if (wire === 0) value = varint();
      else if (wire === 2) { const n = varint(); value = bytes.subarray(i, i + n); i += n; }
      else if (wire === 1) { i += 8; continue; }
      else if (wire === 5) { i += 4; continue; }
      else throw new Error(`wire type ${wire}`);
      if (!fields.has(field)) fields.set(field, []);
      fields.get(field).push(value);
    }
    return fields;
  },
};
const str = (fields, n) => pb.text.decode(fields.get(n)?.[0] || new Uint8Array());
const uint = (fields, n) => fields.get(n)?.[0] || 0;
// An int32 field: `parse` already gives a negative one its sign.
const int = uint;
// A repeated number field: packed (one byte array), or a value each.
const uints = (fields, n) => (fields.get(n) || []).flatMap((v) => typeof v === "number" ? [v] : pb.varints(v));

// ClientMessage: hello = 1, answer = 2, ice = 3, leave = 4, power = 5 (Power: action = 1),
// control = 6 (ControlRequest: wanted = 1).
// Hello: codecs = 1, shadow = 2, user = 3, password = 4. With ?shadow in the address, the page
// only watches.
const shadow = new URLSearchParams(location.search).has("shadow");
// A shadow client's keyboard and pointer act only once the guest's user gave it control.
const shadowControl = { granted: false, asking: false };
const viewOnly = () => shadow && !shadowControl.granted;
const relayOnly = new URLSearchParams(location.search).has("relay");
const hello = (codecs, account) => pb.message((o) => pb.bytes(o, 1, pb.message((h) => {
  codecs.forEach((c) => pb.string(h, 1, c));
  if (shadow) pb.uint(h, 2, 1);
  if (account.user) { pb.string(h, 3, account.user); pb.string(h, 4, account.password); }
})));
const answer = (sdp) => pb.message((o) => pb.bytes(o, 2, pb.message((d) => pb.string(d, 1, sdp))));
const ice = (candidate, mline) => pb.message((o) => pb.bytes(o, 3, pb.message((c) => { pb.string(c, 1, candidate); pb.uint(c, 2, mline); })));
// The user leaves on purpose: the server tells the guest at once, rather than wait for a client
// that lost its connection to come back.
const leaving = () => pb.message((o) => pb.bytes(o, 4, []));
// A power action of the VM, one the offer lists: its reset.
const powerAction = (action) => pb.message((o) => pb.bytes(o, 5, pb.message((p) => pb.uint(p, 1, action))));
// A shadow client asks for control (ControlRequest: wanted = 1), or gives it back.
const controlRequest = (wanted) => pb.message((o) => pb.bytes(o, 6, pb.message((c) => { if (wanted) pb.uint(c, 1, 1); })));

// The VM's signalling, next to its page (/vm/<uuid>/signal), and the peer connection, both new
// for each connection: first with no account, then, if the server asks for one, with what the
// login form gets. A connection lost (the network, a failure or a restart of the server) is
// tried again a few times, with the same account; the end of a session, or a refusal, is not.
let ws = null;
let pc = null;
let account = { user: "", password: "" };
const send = (bytes) => { if (ws?.readyState === WebSocket.OPEN) ws.send(new Uint8Array(bytes)); };

// The video and the sound play in one element. Browsers play sound only after the user did
// something on the page: the element starts muted, and the first click or key unmutes it.
let media = new MediaStream();
const unmute = () => { video.muted = false; };
window.addEventListener("pointerdown", unmute, { once: true });
window.addEventListener("keydown", unmute, { once: true });
// Every data channel of the connection, by its label: those the page uses, and the others, for
// debugging.
let channels = {};

function newPeer() {
  // With ?relay in the address, the media only go through a TURN relay: a check that the relay
  // works, as a client whose network lets no UDP out would use it.
  const peer = new RTCPeerConnection(relayOnly ? { iceTransportPolicy: "relay" } : {});
  pc = peer;
  peer.ontrack = (event) => {
    if (peer !== pc) return;
    // The screen and the sound; the camera tracks only go the other way.
    const screen = peer.getTransceivers().find((t) => t.receiver.track.kind === "video");
    if (event.track.kind === "video" && event.transceiver !== screen) return;
    media.addTrack(event.track);
    if (video.srcObject !== media) video.srcObject = media;
    // Firefox stops playing when a track joins the stream: play again (nothing in Chrome).
    video.play().catch(() => {});
  };
  peer.ondatachannel = ({ channel }) => {
    if (peer !== pc) return;
    channels[channel.label] = channel;
    channel.binaryType = "arraybuffer";
    if (channel.label === "input") input.channel = channel;
    if (channel.label === "pointer") channel.onmessage = (event) => pointerUpdate(new Uint8Array(event.data));
    if (channel.label === "camera") {
      camera.channel = channel;
      channel.onmessage = (event) => cameraMessage(new Uint8Array(event.data));
    }
    if (channel.label === "control") {
      control.channel = channel;
      channel.onopen = () => { control.videoPause(); control.layout(); };
      // ControlMessage: bandwidth_estimate = 3, microphone = 4, pointer_mode = 5,
      // encode_latency = 6; BandwidthEstimate: kbps = 1; Microphone: wanted = 1; PointerMode:
      // relative = 1; EncodeLatency: screen = 1, mean_us = 2, max_us = 3.
      channel.onmessage = (event) => {
        const message = pb.parse(new Uint8Array(event.data));
        if (message.has(3)) control.estimate = uint(pb.parse(message.get(3)[0]), 1);
        if (message.has(6)) {
          const latency = pb.parse(message.get(6)[0]);
          control.latency[uint(latency, 1)] = { mean: uint(latency, 2) / 1000, max: uint(latency, 3) / 1000 };
        }
        if (message.has(5)) pointer.setRelative(uint(pb.parse(message.get(5)[0]), 1) === 1);
        if (message.has(4)) {
          mic.wanted = uint(pb.parse(message.get(4)[0]), 1) === 1;
          mic.apply();
        }
      };
    }
    if (channel.label === "clipboard") {
      clip.channel = channel;
      channel.onmessage = (event) => clipboardMessage(new Uint8Array(event.data));
      channel.onopen = () => clip.focused();
    }
  };
  peer.onicecandidate = (event) => {
    if (peer === pc && event.candidate) send(ice(event.candidate.candidate, event.candidate.sdpMLineIndex || 0));
  };
  peer.onconnectionstatechange = () => {
    if (peer === pc && peer.connectionState === "failed") session.lost(T.lostText);
  };
}

// The mids of the video tracks an offer only receives: the cameras' tracks.
function cameraTracks(sdp) {
  const mids = new Set();
  for (const section of sdp.split(/\r?\nm=/).slice(1)) {
    if (section.startsWith("video") && /\r?\na=recvonly/.test(section)) {
      const mid = section.match(/\r?\na=mid:(\S+)/);
      if (mid) mids.add(mid[1]);
    }
  }
  return mids;
}

// The session, as the page shows it: "connecting", "login", "live", "retrying" (a connection
// lost, tried again) or "ended".
const RETRIES = 5;
const session = {
  phase: "connecting",
  // Connections tried since the session last showed the screen.
  attempt: 0,
  timer: null,
  connect() {
    clearTimeout(this.timer);
    this.teardown();
    if (this.phase !== "retrying") this.phase = "connecting";
    card.show({ title: this.phase === "retrying" ? T.reconnecting : T.connecting, text: T.connectingTo });
    newPeer();
    const socket = new WebSocket(`wss://${location.host}${location.pathname.replace(/\/?$/, "/")}signal`);
    ws = socket;
    socket.binaryType = "arraybuffer";
    socket.onopen = () => {
      // Tell the server which video codecs this browser decodes, and the account, if any.
      // Each with its parameters ("video/VP9;profile-id=1"): the server checks the profile too.
      const codecs = (RTCRtpReceiver.getCapabilities("video")?.codecs || [])
        .map((c) => c.mimeType + (c.sdpFmtpLine ? `;${c.sdpFmtpLine}` : ""));
      send(hello([...new Set(codecs)], account));
    };
    socket.onmessage = (event) => { if (socket === ws) onMessage(event); };
    // The close status says how the session ended (RFC 6455 7.4.1): 1000 a normal end, 1001 the
    // server going away, 1011 a failure of the server; no close frame, the connection lost.
    socket.onclose = (event) => {
      if (socket !== ws || this.phase === "ended" || this.phase === "login") return;
      if (!event.wasClean) this.lost(T.lostText);
      else if (event.code === 1011) this.lost(T.serverFailed);
      else if (event.code === 1001) this.lost(T.serverStopped);
      else this.end({ icon: "ended", title: T.endedTitle, text: T.endedText });
    };
  },
  // The screen shows: the session is on.
  live() {
    if (this.phase === "live" || this.phase === "ended") return;
    this.phase = "live";
    this.attempt = 0;
    card.hide();
    bar.show(2500);
  },
  // The connection is lost: try again, a few times, then give up.
  lost(reason) {
    if (this.phase === "ended" || this.phase === "login") return;
    this.teardown();
    if (this.attempt >= RETRIES) {
      this.end({ icon: "lost", title: T.lostTitle, text: reason });
      return;
    }
    this.attempt += 1;
    this.phase = "retrying";
    let left = Math.min(15, 2 ** (this.attempt - 1));
    const tick = () => {
      card.show({
        icon: "lost", title: T.reconnecting, text: `${reason} ${T.reconnectingIn(left, this.attempt, RETRIES)}`,
        actions: [[T.retryNow, () => this.connect()]],
      });
      if (left-- <= 0) this.connect();
      else this.timer = setTimeout(tick, 1000);
    };
    tick();
  },
  // The session is over: the card says why, with what the user can do; nothing when `again` is
  // null.
  end({ icon, title, text, again = T.reconnect }) {
    clearTimeout(this.timer);
    this.teardown();
    this.phase = "ended";
    const actions = again === null ? [] : [[again, () => { this.attempt = 0; this.connect(); }]];
    card.show({ icon, title, text, actions });
  },
  // The user leaves: said to the server, then a clean close.
  leave() {
    send(leaving());
    this.end({ icon: "ended", title: T.endedTitle, text: T.leftText });
  },
  // Close the connection, and forget what came on it.
  teardown() {
    const socket = ws, peer = pc;
    ws = null;
    pc = null;
    if (socket) {
      socket.onopen = socket.onmessage = socket.onclose = null;
      if (socket.readyState <= WebSocket.OPEN) socket.close(1000, "the client leaves");
    }
    peer?.close();
    screens.stop();
    screens.transceivers = [];
    screens.offered();
    media = new MediaStream();
    video.srcObject = null;
    channels = {};
    input.channel = null;
    // A held ControlLeft press belongs to this session, not to the next one.
    if (input.heldCtrl) { clearTimeout(input.heldCtrl.timer); input.heldCtrl = null; }
    input.keys.clear();
    input.buttons.clear();
    input.syncLocks = true;
    control.channel = null;
    control.estimate = null;
    control.latency = [];
    clip.channel = null;
    clip.answers.clear();
    clip.locked.clear();
    clip.guest = [];
    camera.reset();
    mic.reset();
    pointer.reset();
    quality.reset();
    power.offered([]);
  },
};
video.addEventListener("playing", () => session.live());

// Leaving the page (closed, reloaded, or another address) ends the session: the user leaves,
// then a clean close; the server takes it as the user leaving, not as a network failure.
window.addEventListener("pagehide", () => {
  for (const v of views.slice(1)) v.win.close();
  send(leaving());
  session.phase = "ended";
  session.teardown();
});

// ServerMessage: offer = 1, ice = 2, error = 3, ended = 4, power_done = 5; SessionDescription:
// sdp = 1, vm_name = 2, ice_servers = 3, turn_servers = 4 (TurnServer: urls = 1, username = 2,
// credential = 3), relay_only = 5, power_actions = 6; Ended: reason = 1 (1 another client took
// the session over, 2 the server stops, 3 the guest's user stopped being watched, 4 the sign-in
// expired, 5 the broker withdrew the user's access); PowerDone: action = 1, error = 2; waiting = 6 (the guest's user is asked);
// control = 7 (Control: granted = 1). The server ends a session by closing the WebSocket cleanly.
const onMessage = async (event) => {
  const message = pb.parse(new Uint8Array(event.data));
  const peer = pc;
  if (message.has(1)) {
    const offer = pb.parse(message.get(1)[0]);
    setName(str(offer, 2));
    // power_actions = 6: what the user may ask of the VM (its reset); none without the right.
    power.offered(uints(offer, 6));
    // A shadow session starts without control; the card that waited for the user's consent
    // gives way to the usual one, until the video plays.
    takeControl.set(false);
    if (shadow) card.show({ title: T.connecting, text: T.connectingTo });
    // ice_servers = 3: the STUN server the server asks, for the browser to find its own
    // public address behind a NAT; turn_servers = 4: the relays it may send through when it
    // cannot reach the server directly (only TCP or TLS out). The candidates it finds go to the
    // server as the others; the browser uses a relay only when no direct path works.
    const iceServers = [];
    const stun = (offer.get(3) || []).map((url) => pb.text.decode(url));
    if (stun.length) iceServers.push({ urls: stun });
    for (const bytes of offer.get(4) || []) {
      const turn = pb.parse(bytes);
      const urls = (turn.get(1) || []).map((url) => pb.text.decode(url));
      if (urls.length) iceServers.push({ urls, username: str(turn, 2), credential: str(turn, 3) });
    }
    // relay_only = 5: the media must go through a relay (a broker that is the only exposed
    // machine says so), as ?relay asks.
    const iceTransportPolicy = uint(offer, 5) ? "relay" : peer.getConfiguration().iceTransportPolicy;
    if (iceServers.length || iceTransportPolicy === "relay") {
      peer.setConfiguration({ ...peer.getConfiguration(), iceServers, iceTransportPolicy });
    }
    await peer.setRemoteDescription({ type: "offer", sdp: str(offer, 1) });
    if (peer !== pc) return;
    // Sound both ways: the microphone can then go on the sound's track without renegotiating.
    for (const t of peer.getTransceivers()) if (t.receiver.track.kind === "audio") t.direction = "sendrecv";
    // The video tracks the server receives carry the cameras, from here: sending, with no
    // track until the guest opens a camera. The others are the guest's screens.
    const cameraMids = cameraTracks(str(offer, 1));
    for (const t of peer.getTransceivers()) if (cameraMids.has(t.mid)) t.direction = "sendonly";
    // The other video tracks, in the offer's order: the guest's screens, the first shown here.
    screens.transceivers = peer.getTransceivers()
      .filter((t) => t.receiver.track.kind === "video" && !cameraMids.has(t.mid));
    screens.offered();
    await peer.setLocalDescription(await peer.createAnswer());
    if (peer === pc) send(answer(peer.localDescription.sdp));
  } else if (message.has(2)) {
    const c = pb.parse(message.get(2)[0]);
    await peer.addIceCandidate({ candidate: str(c, 1), sdpMLineIndex: uint(c, 2) });
  } else if (message.has(3)) {
    const error = str(pb.parse(message.get(3)[0]), 1);
    // The server closes next: the error says why, the close adds nothing.
    if (error === "an account is required" || error === "wrong user or password") {
      login.ask(error === "an account is required" ? "" : T.wrongPassword);
    } else {
      session.end({ icon: "error", title: T.errorTitle, text: error });
    }
  } else if (message.has(5)) {
    const done = pb.parse(message.get(5)[0]);
    power.done(uint(done, 1), str(done, 2));
  } else if (message.has(6)) {
    card.show({ title: T.waitingTitle, text: T.waitingText });
  } else if (message.has(7)) {
    takeControl.answered(!!uint(pb.parse(message.get(7)[0]), 1));
  } else if (message.has(4)) {
    const reason = uint(pb.parse(message.get(4)[0]), 1);
    if (reason === 1) {
      session.end({ icon: "swap", title: T.takenOverTitle, text: T.takenOverText, again: T.takeBack });
    } else if (reason === 2) {
      session.lost(T.serverStopped);
    } else if (reason === 3) {
      session.end({ icon: "ended", title: T.consentStoppedTitle, text: T.consentStoppedText });
    } else if (reason === 4) {
      // The sign-in expired: its password is forgotten, the user types it again.
      account.password = "";
      login.ask(T.expired);
    } else if (reason === 5) {
      // No way back from here: the user signs in to the broker again.
      session.end({ icon: "ended", title: T.revokedTitle, text: T.revokedText, again: null });
    } else {
      session.end({ icon: "ended", title: T.endedTitle, text: T.endedText });
    }
  }
};

// The login form, shown when the server asks for an account of the VM's.
const login = {
  ask(message) {
    session.teardown();
    session.phase = "login";
    card.show({ icon: "lock", title: T.signIn, text: T.signInText, login: true });
    $("login-message").textContent = message;
    $(account.user ? "login-password" : "login-user").focus();
  },
};
$("login").addEventListener("submit", (e) => {
  e.preventDefault();
  account = { user: $("login-user").value, password: $("login-password").value };
  $("login-password").value = "";
  session.phase = "connecting";
  session.connect();
});

// ---------------------------------------------------------------------------------------------
// Keyboard and pointer, modelled on RDP: keys by position (the guest applies its own layout),
// lock keys synchronised on focus, everything released when the focus goes.

// KeyboardEvent.code -> PC scancode, set 1. 0xE000 marks the E0 prefix; Pause is apart.
const SCANCODES = {
  Escape: 0x01, Digit1: 0x02, Digit2: 0x03, Digit3: 0x04, Digit4: 0x05, Digit5: 0x06, Digit6: 0x07,
  Digit7: 0x08, Digit8: 0x09, Digit9: 0x0a, Digit0: 0x0b, Minus: 0x0c, Equal: 0x0d, Backspace: 0x0e,
  Tab: 0x0f, KeyQ: 0x10, KeyW: 0x11, KeyE: 0x12, KeyR: 0x13, KeyT: 0x14, KeyY: 0x15, KeyU: 0x16,
  KeyI: 0x17, KeyO: 0x18, KeyP: 0x19, BracketLeft: 0x1a, BracketRight: 0x1b, Enter: 0x1c,
  ControlLeft: 0x1d, KeyA: 0x1e, KeyS: 0x1f, KeyD: 0x20, KeyF: 0x21, KeyG: 0x22, KeyH: 0x23,
  KeyJ: 0x24, KeyK: 0x25, KeyL: 0x26, Semicolon: 0x27, Quote: 0x28, Backquote: 0x29,
  ShiftLeft: 0x2a, Backslash: 0x2b, KeyZ: 0x2c, KeyX: 0x2d, KeyC: 0x2e, KeyV: 0x2f, KeyB: 0x30,
  KeyN: 0x31, KeyM: 0x32, Comma: 0x33, Period: 0x34, Slash: 0x35, ShiftRight: 0x36,
  NumpadMultiply: 0x37, AltLeft: 0x38, Space: 0x39, CapsLock: 0x3a, F1: 0x3b, F2: 0x3c, F3: 0x3d,
  F4: 0x3e, F5: 0x3f, F6: 0x40, F7: 0x41, F8: 0x42, F9: 0x43, F10: 0x44, NumLock: 0x45,
  ScrollLock: 0x46, Numpad7: 0x47, Numpad8: 0x48, Numpad9: 0x49, NumpadSubtract: 0x4a,
  Numpad4: 0x4b, Numpad5: 0x4c, Numpad6: 0x4d, NumpadAdd: 0x4e, Numpad1: 0x4f, Numpad2: 0x50,
  Numpad3: 0x51, Numpad0: 0x52, NumpadDecimal: 0x53, IntlBackslash: 0x56, F11: 0x57, F12: 0x58,
  NumpadEqual: 0x59, KanaMode: 0x70, IntlRo: 0x73, Convert: 0x79, NonConvert: 0x7b, IntlYen: 0x7d,
  NumpadComma: 0x7e,
  NumpadEnter: 0xe01c, ControlRight: 0xe01d, AudioVolumeMute: 0xe020, MediaPlayPause: 0xe022,
  MediaStop: 0xe024, AudioVolumeDown: 0xe02e, AudioVolumeUp: 0xe030, NumpadDivide: 0xe035,
  PrintScreen: 0xe037, AltRight: 0xe038, Home: 0xe047, ArrowUp: 0xe048, PageUp: 0xe049,
  ArrowLeft: 0xe04b, ArrowRight: 0xe04d, End: 0xe04f, ArrowDown: 0xe050, PageDown: 0xe051,
  Insert: 0xe052, Delete: 0xe053, MetaLeft: 0xe05b, MetaRight: 0xe05c, ContextMenu: 0xe05d,
  MediaTrackPrevious: 0xe010, MediaTrackNext: 0xe019,
};

// Input = 1 repeated InputEvent; InputEvent: key = 1, pointer_move = 2, pointer_button = 3,
// wheel = 4, lock_keys = 5.
const ev = {
  key: (scancode, down) => pb.message((e) => pb.bytes(e, 1, pb.message((k) => {
    if (scancode === "Pause") { pb.uint(k, 1, 0x1d); pb.uint(k, 3, 1); }
    else { pb.uint(k, 1, scancode & 0x7f); pb.uint(k, 2, scancode > 0xff ? 1 : 0); }
    pb.uint(k, 4, down ? 1 : 0);
  }))),
  move: (screen, x, y) => pb.message((e) => pb.bytes(e, 2, pb.message((m) => { pb.uint(m, 1, screen); pb.uint(m, 2, x); pb.uint(m, 3, y); }))),
  button: (button, down) => pb.message((e) => pb.bytes(e, 3, pb.message((b) => { pb.uint(b, 1, button); pb.uint(b, 2, down ? 1 : 0); }))),
  wheel: (dx, dy) => pb.message((e) => pb.bytes(e, 4, pb.message((w) => { pb.int(w, 1, dx); pb.int(w, 2, dy); }))),
  motion: (dx, dy) => pb.message((e) => pb.bytes(e, 6, pb.message((m) => { pb.int(m, 1, dx); pb.int(m, 2, dy); }))),
  locks: (e) => pb.message((o) => pb.bytes(o, 5, pb.message((l) => {
    pb.uint(l, 1, e.getModifierState("CapsLock") ? 1 : 0);
    pb.uint(l, 2, e.getModifierState("NumLock") ? 1 : 0);
    pb.uint(l, 3, e.getModifierState("ScrollLock") ? 1 : 0);
  }))),
};

// Windows' AltGr: the system sends a ControlLeft press just before the AltRight one, and its
// release with AltRight's. A Windows guest takes Ctrl+Alt as AltGr; a Linux guest sees Ctrl held
// with AltGr, and its applications take AltGr+E as a shortcut instead of typing €. So, on
// Windows, a ControlLeft press waits for the next event (ALTGR_WAIT_MS at most): an AltRight
// press that is AltGr (its key "AltGraph") within ALTGR_PAIR_MS makes it the system's own,
// dropped with its release; anything else sends it first. Measured on a Windows client: the two
// presses reach the host 34 µs apart, while browsers do not all give them the same timestamp.
const WINDOWS_CLIENT = /Windows/.test(navigator.userAgent);
const ALTGR_WAIT_MS = 100;
const ALTGR_PAIR_MS = 20;

const input = {
  channel: null,
  keys: new Set(),        // scancodes held down
  heldCtrl: null,         // a ControlLeft press held back: {timeStamp, timer}, see WINDOWS_CLIENT
  buttons: new Set(),     // buttons held down
  syncLocks: true,        // wait for a keyboard event after focus returns
  nextLockCheck: 0,
  move: null,             // the latest pointer position, [screen, x, y], sent once per frame
  motion: [0, 0],         // relative moves not sent yet, in guest pixels, sent once per frame
  motionDue: false,       // a frame will send them
  send(events) {
    // A held ControlLeft press was a real one: it goes before what came after it.
    if (this.heldCtrl) events = [...this.sendHeldCtrl(), ...events];
    if (viewOnly() || this.channel?.readyState !== "open" || events.length === 0) return;
    this.channel.send(new Uint8Array(pb.message((o) => events.forEach((e) => pb.bytes(o, 1, e)))));
  },
  // A guest login or desktop switch can reset NumLock without a browser blur.
  // Check again before keypad input, allowing time for guest LED updates.
  withLocks(e, events) {
    if (viewOnly() || this.channel?.readyState !== "open" || !e.getModifierState) return events;
    const now = performance.now();
    if (["NumLock", "CapsLock", "ScrollLock"].includes(e.code)) {
      // The physical key is already forwarded. Don't also toggle it via LockKeys.
      this.syncLocks = true;
      this.nextLockCheck = now + 500;
    } else if (!e.repeat && now >= this.nextLockCheck &&
               (this.syncLocks || e.code.startsWith("Numpad"))) {
      events.unshift(ev.locks(e));
      this.syncLocks = false;
      this.nextLockCheck = now + 500;
    }
    return events;
  },
  // Hold a ControlLeft press back (WINDOWS_CLIENT); it is sent at the latest after ALTGR_WAIT_MS.
  holdCtrl(timeStamp) {
    this.heldCtrl = { timeStamp, timer: setTimeout(() => this.send([]), ALTGR_WAIT_MS) };
  },
  // The held ControlLeft press, as an event to send, if there is one.
  sendHeldCtrl() {
    const held = this.heldCtrl;
    if (!held) return [];
    clearTimeout(held.timer);
    this.heldCtrl = null;
    this.keys.add(SCANCODES.ControlLeft);
    return [ev.key(SCANCODES.ControlLeft, true)];
  },
  // Whether an AltRight press is the second half of Windows' AltGr: then the held ControlLeft is
  // dropped, never sent, and its release (not in `keys`) is not either.
  takeAltGr(e) {
    const held = this.heldCtrl;
    const altGr = e.key === "AltGraph" || e.getModifierState("AltGraph");
    if (!held || e.code !== "AltRight" || !altGr || e.timeStamp - held.timeStamp > ALTGR_PAIR_MS) {
      return false;
    }
    clearTimeout(held.timer);
    this.heldCtrl = null;
    return true;
  },
  releaseAll() {
    if (this.heldCtrl) { clearTimeout(this.heldCtrl.timer); this.heldCtrl = null; }
    const events = [];
    this.keys.forEach((k) => events.push(ev.key(k, false)));
    this.buttons.forEach((b) => events.push(ev.button(b, false)));
    this.keys.clear(); this.buttons.clear();
    this.send(events);
    this.syncLocks = true;
  },
};

// A window showing one guest screen: this page the first, and the windows it opens on the other
// monitors (see `screens`) one each. Each sends its keys, and its pointer as on its screen.
function view(screen, win, videoElement, cursorElement) {
  return {
    screen, win, video: videoElement, cursor: cursorElement,
    // The guest pointer on this screen: its shape (as a CSS cursor, and an image), whether the
    // guest shows it here, and where (relative pointer only).
    css: "default", image: "", hot: [0, 0], visible: true, position: null,
  };
}
const cursor = document.getElementById("cursor");
const views = [view(0, window, video, cursor)];

// The keys the local system takes for itself unless the page holds the keyboard, which a browser
// allows in full screen only (the Keyboard Lock API, `keyboard.lock()`): in a window, the Windows
// key would open both Start menus, the local one and the guest's. As Remote Desktop does by
// default, it then stays local; in full screen, every key goes to the guest.
const LOCAL_KEYS = new Set(["MetaLeft", "MetaRight"]);
const localKey = (v, e) => LOCAL_KEYS.has(e.code) && !v.win.document.fullscreenElement;

function listen(v) {
  v.win.addEventListener("keydown", (e) => {
    if (card.shown() || e.target.closest?.("#bar, #panel")) return;
    const scancode = e.code === "Pause" ? "Pause" : SCANCODES[e.code];
    if (scancode === undefined || localKey(v, e)) return;
    e.preventDefault();
    if (WINDOWS_CLIENT && e.code === "ControlLeft" && !e.repeat && !input.heldCtrl) {
      // The lock keys go now, as for any first key after the focus came back: a lock key
      // pressed while Ctrl waits must not find them still to synchronise.
      input.send(input.withLocks(e, []));
      input.holdCtrl(e.timeStamp);
      return;
    }
    input.takeAltGr(e);
    input.keys.add(scancode);
    input.send(input.withLocks(e, [ev.key(scancode, true)]));
  });
  v.win.addEventListener("keyup", (e) => {
    if (card.shown()) return;
    const scancode = e.code === "Pause" ? "Pause" : SCANCODES[e.code];
    // A ControlLeft tap shorter than the wait: its press goes first (in `send`), then its release.
    if (e.code === "ControlLeft" && input.heldCtrl) input.send([]);
    if (scancode === undefined || !input.keys.has(scancode)) return;
    e.preventDefault();
    input.keys.delete(scancode);
    input.send([ev.key(scancode, false)]);
  });
  v.win.addEventListener("blur", () => input.releaseAll());
  v.win.document.addEventListener("visibilitychange", () => {
    if (v.win.document.hidden) input.releaseAll();
    control.videoPause();
  });

  const video = v.video;
  video.addEventListener("pointermove", (e) => {
    if (viewOnly()) return;
    if (pointer.relative) {
      // The relative pointer stays in this page, which holds it.
      if (v.screen !== 0 || !pointer.locked()) return;
      const scale = guestScale(v);
      input.motion[0] += e.movementX * scale;
      input.motion[1] += e.movementY * scale;
      if (!input.motionDue) {
        input.motionDue = true;
        v.win.requestAnimationFrame(() => {
          input.motionDue = false;
          // Whole pixels; the rest waits for the next moves.
          const [dx, dy] = input.motion.map(Math.trunc);
          input.motion[0] -= dx;
          input.motion[1] -= dy;
          if (dx || dy) input.send([ev.motion(dx, dy)]);
        });
      }
      return;
    }
    const at = locate(e, v);
    if (!at) return;
    if (!input.move) {
      v.win.requestAnimationFrame(() => { const [screen, x, y] = input.move; input.move = null; input.send([ev.move(screen, x, y)]); });
    }
    input.move = at;
  });
  video.addEventListener("pointerdown", (e) => {
    // Its default action is cancelled below, so the focus would stay on a toolbar or panel
    // control, whose keys the guest does not get: a click on the guest gives it the keyboard.
    const focused = v.win.document.activeElement;
    if (focused?.closest?.("#bar, #panel")) focused.blur();
    const button = BUTTONS[e.button];
    if (viewOnly()) return;
    if (pointer.relative) {
      e.preventDefault();
      if (v.screen !== 0) return;
      // The first click takes the pointer, and goes no further.
      if (!pointer.locked()) { video.requestPointerLock(); return; }
      if (!button) return;
      input.buttons.add(button);
      input.send([ev.button(button, true)]);
      return;
    }
    const p = guestPixel(e, v);
    if (!button || !p) return;
    e.preventDefault();
    video.setPointerCapture(e.pointerId);
    input.buttons.add(button);
    input.send([ev.move(v.screen, p[0], p[1]), ev.button(button, true)]);
  });
  video.addEventListener("pointerup", (e) => {
    const button = BUTTONS[e.button];
    if (!button) return;
    e.preventDefault();
    input.buttons.delete(button);
    input.send([ev.button(button, false)]);
  });
  video.addEventListener("contextmenu", (e) => e.preventDefault());
  // Wheel in 1/120 of a notch, positive up and right. Browsers count a notch as about 100 pixels
  // or 3 lines.
  video.addEventListener("wheel", (e) => {
    e.preventDefault();
    const unit = e.deltaMode === 0 ? 1.2 : e.deltaMode === 1 ? 40 : 120;
    input.send([ev.wheel(Math.round(e.deltaX * unit), Math.round(-e.deltaY * unit))]);
  }, { passive: false });
  v.win.addEventListener("resize", () => pointer.draw());
  video.addEventListener("resize", () => pointer.draw());
  acceptDrops(v);
}

// Files dropped on a window of the page: offered on the guest clipboard, for a paste there. A
// browser gives a page the files dropped on it, not those of the local clipboard. Whatever is
// dropped, the browser must not open it in place of the session.
function acceptDrops(v) {
  const doc = v.win.document;
  const files = (e) => e.dataTransfer?.types.includes("Files");
  let over = 0;
  const shown = (on) => { if (v.screen === 0) $("drop").hidden = !on; };
  doc.addEventListener("dragenter", (e) => {
    if (!files(e)) return;
    e.preventDefault();
    if (++over === 1) shown(!shadow && !card.shown());
  });
  doc.addEventListener("dragover", (e) => {
    if (!files(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = shadow || card.shown() ? "none" : "copy";
  });
  doc.addEventListener("dragleave", (e) => {
    if (files(e) && --over <= 0) { over = 0; shown(false); }
  });
  doc.addEventListener("drop", (e) => {
    if (!files(e)) return;
    e.preventDefault();
    over = 0;
    shown(false);
    if (shadow || card.shown()) return;
    droppedFiles(e.dataTransfer).then((list) => {
      const count = list.filter((f) => !f.directory).length;
      if (list.length === 0) { toast.show(T.filesNone); return; }
      clip.offerFiles(list);
      toast.show(T.filesReady(count || list.length), 6000);
    }).catch((err) => console.warn("drop:", err));
  });
}

// What was dropped, as the clipboard's file list: each file and directory with its path within
// the drop, a directory before what it holds. The entries must be taken during the drop event:
// the browser empties the DataTransfer after it.
function droppedFiles(dataTransfer) {
  const entries = [...dataTransfer.items].filter((i) => i.kind === "file")
    .map((i) => i.webkitGetAsEntry?.()).filter(Boolean);
  const plain = [...dataTransfer.files];
  return (async () => {
    const out = [];
    if (entries.length === 0) {
      for (const file of plain) out.push({ path: file.name, directory: false, size: file.size, modified: file.lastModified, file });
      return out;
    }
    const walk = async (entry, path) => {
      if (entry.isDirectory) {
        out.push({ path, directory: true, size: 0, modified: 0 });
        const reader = entry.createReader();
        // A directory's entries come in batches, until an empty one.
        for (;;) {
          const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
          if (batch.length === 0) break;
          for (const child of batch) await walk(child, `${path}/${child.name}`);
        }
      } else {
        const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
        out.push({ path, directory: false, size: file.size, modified: file.lastModified, file });
      }
    };
    for (const entry of entries) await walk(entry, entry.name);
    return out;
  })();
}

// The pixel of the guest screen under the pointer, the video being scaled to fit the window
// (object-fit: contain) with bars around it.
function guestPixel(e, v) {
  const w = v.video.videoWidth, h = v.video.videoHeight;
  if (!w || !h) return null;
  const r = v.video.getBoundingClientRect();
  const scale = Math.min(r.width / w, r.height / h);
  const x = (e.clientX - r.left - (r.width - w * scale) / 2) / scale;
  const y = (e.clientY - r.top - (r.height - h * scale) / 2) / scale;
  return [Math.min(w - 1, Math.max(0, Math.floor(x))), Math.min(h - 1, Math.max(0, Math.floor(y)))];
}

// The guest screen and pixel under the pointer, [screen, x, y], for an event of `from`'s window.
// While a button is down, the browser sends the moves to the window the drag started in,
// wherever the pointer goes: over another of the page's windows, the pointer is on that one's
// screen, found by the windows' places on the desktop; elsewhere, on `from`'s edge. As the
// native client does (its `screens::locate`): a guest window dragged from one monitor to the
// next follows the pointer.
function locate(e, from) {
  const inside = (v, x, y) => x >= 0 && y >= 0 && x < v.win.innerWidth && y < v.win.innerHeight;
  if (views.length > 1 && !inside(from, e.clientX, e.clientY)) {
    for (const v of views) {
      if (v === from) continue;
      // The window's content on the desktop: its frame's place, less the borders and the title
      // bar (none in full screen).
      const w = v.win;
      const x = e.screenX - (w.screenX + (w.outerWidth - w.innerWidth) / 2);
      const y = e.screenY - (w.screenY + (w.outerHeight - w.innerHeight));
      if (inside(v, x, y)) {
        const p = guestPixel({ clientX: x, clientY: y }, v);
        return p && [v.screen, ...p];
      }
    }
  }
  const p = guestPixel(e, from);
  return p && [from.screen, ...p];
}

// Button: left = 1, middle = 2, right = 3, back = 4, forward = 5; DOM numbers them from 0.
const BUTTONS = [1, 2, 3, 4, 5];
// Client pixels to guest pixels, for relative moves: the guest's own scale on the page.
function guestScale(v) {
  const w = v.video.videoWidth, h = v.video.videoHeight, r = v.video.getBoundingClientRect();
  return w && h && r.width && r.height ? 1 / Math.min(r.width / w, r.height / h) : 1;
}

// The guest pointer. Absolute (the guest places it where the user points): drawn by the browser
// as its own cursor over each screen's video. Relative (the guest only takes moves: no tablet):
// this page holds the system pointer (Pointer Lock) once the user clicks the
// screen, sends its moves, and draws the guest pointer where the guest puts it.
// PointerUpdate: shape = 1, visible = 2, screen = 3, position = 4; PointerShape: width, height,
// hot_x, hot_y, rgba; PointerPosition: x, y.
const hint = document.getElementById("hint");
const pointer = {
  relative: false,
  // Forget the guest pointer of a connection that ended.
  reset() {
    for (const v of views) Object.assign(v, { css: "default", image: "", hot: [0, 0], visible: true, position: null });
    if (this.locked()) document.exitPointerLock();
    this.relative = false;
    this.draw();
  },
  locked: () => document.pointerLockElement === video,
  setRelative(relative) {
    this.relative = relative;
    if (!relative && this.locked()) document.exitPointerLock();
    this.draw();
  },
  draw() {
    // A shadow client only watches, unless it was given control: it sees the guest pointer, and
    // takes none.
    hint.hidden = !this.relative || this.locked() || !input.channel || viewOnly() || card.shown();
    views.forEach((v) => this.drawOn(v));
  },
  // The guest pixel (x, y) on the window, the video being scaled to fit (object-fit: contain).
  drawOn(v) {
    v.video.style.cursor = this.relative ? "default" : v.visible ? v.css : "none";
    const w = v.video.videoWidth, h = v.video.videoHeight;
    if (!this.relative || !v.visible || !v.position || !v.image || !w || !h) {
      v.cursor.style.display = "none";
      return;
    }
    const r = v.video.getBoundingClientRect();
    const scale = Math.min(r.width / w, r.height / h);
    const [x, y] = v.position;
    v.cursor.src = v.image;
    v.cursor.style.left = `${r.left + (r.width - w * scale) / 2 + x * scale - v.hot[0]}px`;
    v.cursor.style.top = `${r.top + (r.height - h * scale) / 2 + y * scale - v.hot[1]}px`;
    v.cursor.style.display = "block";
  },
};
function pointerUpdate(bytes) {
  const update = pb.parse(bytes);
  // The screens shown here only.
  const v = views[uint(update, 3)];
  if (!v) return;
  if (update.has(1)) {
    const s = pb.parse(update.get(1)[0]);
    const [w, h] = [uint(s, 1), uint(s, 2)];
    const canvas = document.createElement("canvas");
    canvas.width = w; canvas.height = h;
    if (w && h) canvas.getContext("2d").putImageData(new ImageData(new Uint8ClampedArray(s.get(5)[0]), w, h), 0, 0);
    v.image = canvas.toDataURL();
    v.hot = [uint(s, 3), uint(s, 4)];
    v.css = `url(${v.image}) ${v.hot[0]} ${v.hot[1]}, default`;
  }
  if (update.has(2)) v.visible = update.get(2)[0] !== 0;
  if (update.has(4)) {
    const p = pb.parse(update.get(4)[0]);
    v.position = [uint(p, 1), uint(p, 2)];
  }
  pointer.draw();
}
document.addEventListener("pointerlockchange", () => {
  // The guest keeps no button pressed that the page no longer sees released.
  if (!pointer.locked()) input.releaseAll();
  pointer.draw();
});
listen(views[0]);

// ---------------------------------------------------------------------------------------------
// Clipboard, modelled on RDP: whoever copied last owns it, and the data move when someone
// pastes. A page cannot watch the local clipboard: it reads it when it gets the focus, and
// offers it to the guest if it changed. What the guest copies is written to the local
// clipboard at once, or when the page gets the focus back. Browsers give the clipboard to
// pages in HTTPS (or from localhost) only.
// ClipboardMessage: grab = 1, release = 2, request = 3, data = 4.

// CHUNK: MAX_CHUNK of qdw-protocol, so that a whole message fits in 64 KiB.
const TEXT = "text/plain;charset=utf-8", PNG = "image/png", CHUNK = 60 * 1024;
// Files and directories (FILE_LIST_MIME of qdw-protocol): the data is a ClipboardFileList.
const FILES = "application/vnd.qdw.file-list";
const clip = {
  channel: null,
  guest: [],             // the types the guest clipboard holds
  guestPending: false,   // the guest copied while the page had no focus
  local: {},             // what this client copied, offered to the guest: { text, png, files }
  locked: new Map(),     // clip_data_id -> the files the guest locked, readable until unlocked
  written: {},           // what the page last wrote to the local clipboard, or offered
  answers: new Map(),    // request id -> chunks received
  nextId: 1,
  send(build) {
    if (this.channel?.readyState === "open") this.channel.send(new Uint8Array(pb.message(build)));
  },
  // Send, once the channel's buffer is low: a file's pieces would otherwise pile up in it, and a
  // browser closes a channel whose buffer overflows.
  async sendPaced(build) {
    const channel = this.channel;
    if (channel?.readyState !== "open") return;
    if (channel.bufferedAmount > 1024 * 1024) {
      channel.bufferedAmountLowThreshold = 256 * 1024;
      await new Promise((resolve) => channel.addEventListener("bufferedamountlow", resolve, { once: true }));
    }
    if (channel === this.channel && channel.readyState === "open") channel.send(new Uint8Array(pb.message(build)));
  },
  // Offer files to the guest, from a drop: its clipboard holds them, and a paste in the guest
  // copies them there. `files`: [{ path, directory, size, modified, file }], a directory before
  // what it holds.
  offerFiles(files) {
    if (files.length === 0) return;
    this.local = { files };
    this.send((o) => pb.bytes(o, 1, pb.message((g) => pb.string(g, 1, FILES))));
  },
  // ClipboardFileList: files = 1; ClipboardFile: path = 1, directory = 2, size = 3,
  // modified_ms = 4.
  fileList(files) {
    return new Uint8Array(pb.message((l) => files.forEach((f) => pb.bytes(l, 1, pb.message((m) => {
      pb.string(m, 1, f.path);
      if (f.directory) pb.uint(m, 2, 1);
      if (f.size) pb.uint(m, 3, f.size);
      if (f.modified > 0) pb.uint(m, 4, f.modified);
    })))));
  },
  // The guest reads a dropped file: its size, or a piece. ClipboardFileRequest: id = 1, index = 2,
  // size = 3, offset = 4, length = 5, clip_data_id = 6; ClipboardFileData: id = 1, size = 2,
  // data = 3, last = 4, failed = 5.
  async fileRequest(r) {
    const id = uint(r, 1);
    const files = r.has(6) ? this.locked.get(uint(r, 6)) : this.local.files;
    const f = files?.[uint(r, 2)];
    const reply = (build) => this.sendPaced((o) => pb.bytes(o, 8, pb.message((d) => { pb.uint(d, 1, id); build(d); })));
    if (!f || f.directory) return reply((d) => { pb.uint(d, 4, 1); pb.uint(d, 5, 1); });
    if (uint(r, 3)) return reply((d) => { pb.uint(d, 2, f.size); pb.uint(d, 4, 1); });
    const offset = uint(r, 4);
    let bytes;
    try {
      bytes = new Uint8Array(await f.file.slice(offset, offset + uint(r, 5)).arrayBuffer());
    } catch (e) {
      // The file went, or changed, since the drop.
      console.warn("dropped file", f.path, e);
      return reply((d) => { pb.uint(d, 4, 1); pb.uint(d, 5, 1); });
    }
    let at = 0;
    do {
      const chunk = bytes.subarray(at, at + CHUNK);
      at += CHUNK;
      const last = at >= bytes.length;
      await reply((d) => { pb.bytes(d, 3, chunk); if (last) pb.uint(d, 4, 1); });
    } while (at < bytes.length);
  },
  // One of the page's windows has the focus: offer what was copied locally, or take what the
  // guest copied.
  async focused() {
    if (!window.isSecureContext || !focusedWindow()) return;
    if (!(await this.readLocal()) && this.guestPending) this.fetchGuest();
  },
  // Offer the local clipboard to the guest if it changed. True if it did.
  async readLocal() {
    let text, png;
    try {
      for (const item of await focusedWindow().navigator.clipboard.read()) {
        if (item.types.includes("text/plain")) text = await (await item.getType("text/plain")).text();
        if (item.types.includes("image/png")) png = await item.getType("image/png");
      }
    } catch { return false; }   // no permission, or nothing readable
    const same = text === this.written.text && png?.size === this.written.png?.size;
    if (same || (text === undefined && png === undefined)) return false;
    this.local = { text, png };
    this.written = { text, png };
    const mimes = [...(text !== undefined ? [TEXT] : []), ...(png ? [PNG] : [])];
    this.send((o) => pb.bytes(o, 1, pb.message((g) => mimes.forEach((m) => pb.string(g, 1, m)))));
    return true;
  },
  // Ask the guest for its clipboard, text first.
  fetchGuest() {
    this.guestPending = false;
    const mime = this.guest.includes(TEXT) ? TEXT : this.guest.includes(PNG) ? PNG : null;
    if (!mime) return;
    const id = this.nextId++;
    this.answers.set(id, []);
    this.send((o) => pb.bytes(o, 3, pb.message((r) => { pb.uint(r, 1, id); pb.string(r, 2, mime); })));
  },
  // Answer the guest's paste of what this client copied, in chunks.
  answer(id, mimes) {
    const send = (mime, bytes) => {
      let offset = 0;
      do {
        const chunk = bytes.subarray(offset, offset + CHUNK);
        offset += CHUNK;
        const last = offset >= bytes.length;
        this.send((o) => pb.bytes(o, 4, pb.message((d) => {
          pb.uint(d, 1, id); pb.string(d, 2, mime); pb.bytes(d, 3, chunk); pb.uint(d, 4, last ? 1 : 0);
        })));
      } while (offset < bytes.length);
    };
    if (mimes.includes(FILES) && this.local.files) return send(FILES, this.fileList(this.local.files));
    if (mimes.includes(TEXT) && this.local.text !== undefined) return send(TEXT, pb.utf8.encode(this.local.text));
    if (mimes.includes(PNG) && this.local.png) {
      return this.local.png.arrayBuffer().then((b) => send(PNG, new Uint8Array(b)));
    }
    send("", new Uint8Array());
  },
};

async function clipboardMessage(bytes) {
  const message = pb.parse(bytes);
  // ClipboardLock, ClipboardUnlock: clip_data_id = 1.
  if (message.has(5)) {
    if (clip.local.files) clip.locked.set(uint(pb.parse(message.get(5)[0]), 1), clip.local.files);
  } else if (message.has(6)) {
    clip.locked.delete(uint(pb.parse(message.get(6)[0]), 1));
  } else if (message.has(7)) {
    await clip.fileRequest(pb.parse(message.get(7)[0]));
  } else if (message.has(1)) {
    clip.guest = (pb.parse(message.get(1)[0]).get(1) || []).map((m) => pb.text.decode(m));
    if (focusedWindow()) clip.fetchGuest(); else clip.guestPending = true;
  } else if (message.has(2)) {
    clip.guest = [];
    clip.guestPending = false;
  } else if (message.has(3)) {
    const r = pb.parse(message.get(3)[0]);
    clip.answer(uint(r, 1), (r.get(2) || []).map((m) => pb.text.decode(m)));
  } else if (message.has(4)) {
    const d = pb.parse(message.get(4)[0]);
    const id = uint(d, 1), chunks = clip.answers.get(id);
    if (!chunks) return;
    chunks.push(d.get(3)?.[0] || new Uint8Array());
    if (!uint(d, 4)) return;
    clip.answers.delete(id);
    const mime = str(d, 2), data = new Blob(chunks);
    const win = focusedWindow() || window;
    try {
      if (mime === TEXT) {
        const text = await data.text();
        clip.written = { text };
        await win.navigator.clipboard.writeText(text);
      } else if (mime === PNG) {
        const png = new Blob([data], { type: PNG });
        clip.written = { png };
        await win.navigator.clipboard.write([new win.ClipboardItem({ [PNG]: png })]);
      }
    } catch { clip.guestPending = true; }   // no focus or no permission: try again later
  }
}
// The window of the page's that has the focus, if any: browsers let it alone use the clipboard.
const focusedWindow = () => views.find((v) => v.win.document.hasFocus())?.win;
window.addEventListener("focus", () => clip.focused());

// The microphone, as the guest wants it: the button allows it (browsers want a click and a
// permission), and the microphone then opens only while an application in the guest records
// (the server says so on the control channel), sent on the sound's track; the browser shows it
// in use only then. A second click disallows it.
const micButton = $("mic");
if (shadow) micButton.hidden = true;
const mic = {
  allowed: false,
  // Whether the guest records.
  wanted: false,
  track: null,
  // Opening and closing, one after the other.
  queue: Promise.resolve(),
  apply() {
    this.queue = this.queue.then(() => this.update());
  },
  async update() {
    const sender = pc?.getTransceivers().find((t) => t.receiver.track.kind === "audio")?.sender;
    if (this.allowed && this.wanted && !this.track && sender) {
      try {
        const stream = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
        });
        this.track = stream.getAudioTracks()[0];
        await sender.replaceTrack(this.track);
      } catch (e) {
        console.error("microphone", e);
        this.refused(e);
      }
    } else if (!(this.allowed && this.wanted) && this.track) {
      this.track.stop();
      this.track = null;
      if (sender) await sender.replaceTrack(null);
    }
    this.label();
  },
  refused(e) {
    // NotAllowedError: refused, or blocked for this site (the address bar shows it).
    this.allowed = false;
    toast.show(e.name === "NotAllowedError" ? T.micBlocked : T.micError(e.message));
  },
  // The connection ended: the microphone closes; allowed, it opens again on the next when the
  // guest records.
  reset() {
    this.track?.stop();
    this.track = null;
    this.wanted = false;
    this.label();
  },
  label() {
    micButton.classList.toggle("off", !this.allowed);
    micButton.classList.toggle("on", this.allowed && !this.track);
    micButton.classList.toggle("live", !!this.track);
    tip("mic", !this.allowed ? T.micOff : this.track ? T.micOn : T.micReady);
  },
};
mic.label();
micButton.addEventListener("click", () => {
  if (!navigator.mediaDevices) {
    toast.show(T.micHttps);
    return;
  }
  mic.allowed = !mic.allowed;
  if (mic.allowed && !mic.wanted) {
    // Ask the permission now, on the click, rather than when the guest starts recording.
    mic.queue = mic.queue.then(async () => {
      try {
        const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
        for (const track of stream.getTracks()) track.stop();
      } catch (e) {
        console.error("microphone", e);
        mic.refused(e);
      }
    });
  }
  mic.apply();
});

// Video paused while the page is hidden (a tab in the background, a minimized window, or one
// covered whole), and the windows it opened on other monitors too: the server stops encoding
// and sending it, and sends a keyframe when one shows again. The sound goes on. ControlMessage: video_pause = 1; VideoPause: paused = 1.
const control = {
  channel: null,
  // The server's estimate of the bandwidth to this page, in kbit/s.
  estimate: null,
  // The server's latency for each screen's frames over the last second, in ms: { mean, max }.
  latency: [],
  videoPause() {
    if (this.channel?.readyState !== "open") return;
    const paused = views.every((v) => v.win.document.hidden);
    this.channel.send(new Uint8Array(pb.message((o) => pb.bytes(o, 1, pb.message((v) => pb.uint(v, 1, paused ? 1 : 0))))));
  },
};

// The guest's screen at the size of the window, in device pixels, so that the video shows
// unscaled; or, while the page shows the guest's screens on all monitors, one screen per monitor
// (`screens.monitors`). The server waits for the layout to settle. ControlMessage:
// monitor_layout = 2; MonitorLayout: monitors = 1; Monitor: x = 1, y = 2, width = 3, height = 4.
control.layout = function () {
  if (shadow || this.channel?.readyState !== "open") return;
  const monitors = screens.monitors || [{
    x: 0, y: 0,
    width: Math.round(window.innerWidth * devicePixelRatio),
    height: Math.round(window.innerHeight * devicePixelRatio),
  }];
  this.channel.send(new Uint8Array(pb.message((o) => pb.bytes(o, 2, pb.message((l) => {
    for (const m of monitors) {
      pb.bytes(l, 1, pb.message((b) => {
        pb.int(b, 1, m.x); pb.int(b, 2, m.y); pb.uint(b, 3, m.width); pb.uint(b, 4, m.height);
      }));
    }
  })))));
};
window.addEventListener("resize", () => { if (!screens.monitors) control.layout(); });

// Once a second: what is decoded, and how well, for the screen shown here: the latency and a
// coloured dot in the toolbar, the rest in the details panel. The figures cover the last
// `WINDOW_MS`, not the last second alone: over a network that varies, a second's figures jump
// at every sample and are missing for any second with no frame decoded.
const WINDOW_MS = 5000;
// A worse level shows at once; a better one only once it has held this long, so that the dot
// does not blink between two levels.
const RECOVERY_MS = 5000;
// With no frame decoded for this long the picture is stalled: poor, whatever the figures say.
// A still desktop is still sent at 4 frames a second (the server's static floor).
const STALL_MS = 2000;
const LEVELS = ["good", "fair", "poor"];
const perUnit = (now, before, total, count) => {
  if (!before) return null;
  const n = now[count] - before[count];
  return n > 0 ? (now[total] - before[total]) / n : null;
};
// How the session goes over the window, for the user: "good", "fair" or "poor", and what holds
// it back the most, if anything. `stalled` when no frame was decoded for `STALL_MS`. `total` is
// the latency in ms; `lost` counts packets lost;
// `network` (half the round trip), `server`, `buffered` (the jitter buffer) and `decoding` are
// the shares of the latency, in ms; `estimate` in kbit/s. The browser's frozen frames do not
// count: it counts a freeze for an interval between two frames of at least the larger of 3
// times and 150 ms more than the mean of the last 30 (webrtc-stats, freezeCount), and a
// desktop that stops moving, sent then at 4 frames a second, makes one with no picture held up.
function diagnose({ stalled, total, lost, network, server, buffered, decoding, estimate }) {
  if (stalled) return { level: "poor", cause: "stalled" };
  if (total == null) return { level: null, cause: null };
  const level = total > 150 ? "poor" : total > 60 || lost > 0 ? "fair" : "good";
  if (level === "good") return { level, cause: null };
  if (lost > 0) return { level, cause: "losses" };
  // The largest share past what it takes when all goes well.
  const shares = [
    ["slowNetwork", (network ?? 0) - 30],
    ["unsteadyNetwork", (buffered ?? 0) - 40],
    ["slowDecoding", (decoding ?? 0) - 15],
    ["busyServer", (server ?? 0) - 25],
  ].filter(([, over]) => over > 0).sort((x, y) => y[1] - x[1]);
  if (shares.length) return { level, cause: shares[0][0] };
  if (estimate != null && estimate < 5000) return { level, cause: "lowBandwidth" };
  return { level, cause: null };
}

// The video codec, as a user knows it.
const CODEC_NAMES = { AV1: "AV1", VP9: "VP9", VP8: "VP8", H264: "H.264", H265: "HEVC (H.265)" };

const quality = {
  // The samples of the window, oldest first: { at, inbound, audio, pair, server, rtt }.
  history: [],
  // The level and cause shown, and since when a better level has held (see `RECOVERY_MS`).
  level: null, cause: null, betterSince: null,
  // The frames decoded at the last count that changed, and when (see `STALL_MS`).
  frames: null, decodedAt: null,
  reset() {
    this.history = [];
    this.level = this.cause = this.betterSince = this.frames = this.decodedAt = null;
    $("quality").className = "";
    $("latency").textContent = "";
  },
  // The level to show: a worse one at once, a better one once it has held for `RECOVERY_MS`.
  // None (not measured) keeps the one shown.
  steady(level, cause, now) {
    if (level == null) return;
    if (this.level == null || LEVELS.indexOf(level) >= LEVELS.indexOf(this.level)) {
      this.level = level;
      this.cause = cause;
      this.betterSince = null;
      return;
    }
    this.betterSince ??= now;
    if (now - this.betterSince >= RECOVERY_MS) {
      this.level = level;
      this.cause = cause;
      this.betterSince = null;
    }
  },
  // A list of the details panel, `id`: [label, value] rows; a value may be an element.
  rows(id, rows) {
    if ($("panel").hidden) return;
    $(id).replaceChildren(...rows.map(([label, value]) => {
      const row = document.createElement("div");
      const dt = document.createElement("dt"), dd = document.createElement("dd");
      dt.textContent = label;
      if (value instanceof Node) dd.append(value); else dd.textContent = value;
      row.append(dt, dd);
      return row;
    }));
  },
  // The panel before there is video to describe.
  showMeasurements(available) {
    $("panel-waiting").hidden = available;
    for (const id of ["panel-quality", "panel-rows", "panel-tech"]) $(id).hidden = !available;
  },
  async sample() {
    const peer = pc;
    if (!peer || session.phase !== "live") {
      this.showMeasurements(false);
      return;
    }
    const report = await peer.getStats();
    if (peer !== pc || session.phase !== "live") return;
    let inbound = null, audio = null, pair = null;
    const codecs = new Map();
    // The video statistics of the screen shown, the first: not of another screen's track.
    const shown = peer.getTransceivers().find((t) => t.receiver.track.kind === "video");
    report.forEach((s) => {
      if (s.type === "inbound-rtp" && s.kind === "video"
        && (!shown || s.trackIdentifier === shown.receiver.track.id)) inbound = s;
      if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded") pair = s;
      if (s.type === "inbound-rtp" && s.kind === "audio") audio = s;
      if (s.type === "codec") codecs.set(s.id, s);
    });
    if (!inbound) {
      this.showMeasurements(false);
      return;
    }
    const now = performance.now();
    // Another screen shown starts its own window: its counters are not the same.
    if (this.history.at(-1)?.inbound.trackIdentifier !== inbound.trackIdentifier) {
      this.history = [];
      this.frames = null;
    }
    this.history.push({
      at: now, inbound, audio, pair,
      server: control.latency[0]?.mean, rtt: pair?.currentRoundTripTime,
    });
    while (now - this.history[0].at > WINDOW_MS) this.history.shift();
    // The figures compare with the oldest sample of the window.
    const first = this.history.length > 1 ? this.history[0] : null;
    const last = first?.inbound;
    if (this.frames !== inbound.framesDecoded) {
      this.frames = inbound.framesDecoded;
      this.decodedAt = now;
    }
    const stalled = now - this.decodedAt >= STALL_MS;
    const codec = codecs.get(inbound.codecId);
    const kbps = last ? (8 * (inbound.bytesReceived - last.bytesReceived)) / (inbound.timestamp - last.timestamp) : 0;
    // All the page receives, over the window: every screen, the sound and the data channels
    // (clipboard, USB, printers), on the connection's pair. A new pair (the path changed)
    // starts its own count, from its oldest sample.
    const lastPair = this.history.find((h) => h !== this.history.at(-1) && h.pair?.id === pair?.id)?.pair;
    const totalKbps = pair && lastPair
      ? (8 * (pair.bytesReceived - lastPair.bytesReceived)) / (pair.timestamp - lastPair.timestamp) : null;
    // From the guest's drawing to the decoded picture, over the window, in ms: the server's
    // share, half the round trip, then here from the first packet of a frame to its decoding
    // (the jitter buffer within it). The display is not counted.
    const mean = (key) => {
      const values = this.history.map((h) => h[key]).filter((v) => v != null);
      return values.length ? values.reduce((a, b) => a + b, 0) / values.length : null;
    };
    const serverMean = mean("server");
    const server = serverMean == null ? null : { mean: serverMean };
    const rtt = mean("rtt");
    const network = rtt != null ? (rtt * 1000) / 2 : null;
    const processing = perUnit(inbound, last, "totalProcessingDelay", "framesDecoded");
    const buffered = perUnit(inbound, last, "jitterBufferDelay", "jitterBufferEmittedCount");
    const decoding = perUnit(inbound, last, "totalDecodeTime", "framesDecoded");
    const assembly = perUnit(inbound, last, "totalAssemblyTime", "framesAssembledFromMultiplePackets");
    const total = server && network != null && processing != null ? server.mean + network + processing * 1000 : null;
    const ms = (v) => (v == null ? "?" : `${num(v)} ms`);
    const lost = last ? (inbound.packetsLost || 0) - (last.packetsLost || 0) : 0;
    const diagnosed = diagnose({
      stalled, total, lost, network, server: server?.mean,
      buffered: buffered == null ? null : buffered * 1000,
      decoding: decoding == null ? null : decoding * 1000,
      estimate: control.estimate,
    });
    this.steady(diagnosed.level, diagnosed.cause, now);
    const { level, cause } = this;
    const i = T.info;
    $("quality").className = level ?? "";
    $("quality").title = level ? `${i.quality}: ${i.levels[level]}${cause ? ` (${i.causes[cause]})` : ""}` : "";
    // Not measured (no round trip yet): the latency shown stays.
    if (total != null) $("latency").textContent = `${Math.round(total)} ms`;
    // The sound over the window: the share of samples the browser made up for packets late or
    // lost, and how long its jitter buffer holds them.
    let sound = "-", soundTech = "-";
    const lastAudio = first?.audio;
    if (audio && lastAudio) {
      const samples = audio.totalSamplesReceived - lastAudio.totalSamplesReceived;
      const concealed = audio.concealedSamples - lastAudio.concealedSamples;
      const emitted = audio.jitterBufferEmittedCount - lastAudio.jitterBufferEmittedCount;
      const held = audio.jitterBufferDelay - lastAudio.jitterBufferDelay;
      const share = samples > 0 ? (100 * concealed) / samples : 0;
      sound = share < 1 ? i.smooth : share < 5 ? i.someGaps : i.manyGaps;
      soundTech = T.rows.soundValue(num((audio.jitter || 0) * 1000), num(share),
        emitted > 0 ? num((1000 * held) / emitted, 0) : "?", audio.packetsLost || 0);
    }
    // For the user: how it goes, and why when it goes badly.
    const levelText = document.createElement("span");
    if (level) {
      const mark = document.createElement("span");
      mark.className = `level ${level}`;
      mark.textContent = i.levels[level];
      levelText.append(mark);
      if (cause) {
        const reason = document.createElement("span");
        reason.className = "quality-reason";
        reason.textContent = i.causes[cause];
        levelText.append(reason);
      }
    } else {
      levelText.textContent = i.measuring;
    }
    const name = codec ? codec.mimeType.replace(/^video\//, "") : null;
    const decoder = inbound.powerEfficientDecoder === true ? i.byGpu
      : inbound.powerEfficientDecoder === false ? i.byCpu : null;
    const estimate = control.estimate == null ? null : num(control.estimate / 1000);
    this.showMeasurements(true);
    this.rows("panel-quality", [[i.quality, levelText]]);
    this.rows("panel-rows", [
      [i.responsiveness, total == null ? "?" : `${Math.round(total)} ms`],
      [i.picture, i.pictureValue(inbound.frameWidth || 0, inbound.frameHeight || 0, (inbound.framesPerSecond || 0).toFixed(0))],
      [i.bitrate, totalKbps == null ? "?" : i.bitrateValue(num(totalKbps / 1000), estimate)],
      [i.sound, sound],
      [i.video, [name ? CODEC_NAMES[name] ?? name : "?", decoder].filter(Boolean).join(", ")],
    ]);
    // For the support: the figures behind.
    const r = T.rows;
    this.rows("panel-tech-rows", [
      [r.codec, codec ? name + (codec.sdpFmtpLine ? ` (${codec.sdpFmtpLine})` : "") : "?"],
      [r.decoder, `${inbound.decoderImplementation || "?"}${inbound.powerEfficientDecoder ? ` (${r.hardware})` : ""}`],
      [r.estimate, estimate == null ? "?" : `${estimate} Mbit/s`],
      [r.shownVideo, `${num(kbps / 1000)} Mbit/s`],
      [r.latency, ms(total)],
      [r.breakdown, r.breakdownValue(ms(server?.mean), ms(network), ms(processing == null ? null : processing * 1000))],
      // The browser's share, over the window: from a frame's first packet to its last
      // (totalAssemblyTime, frames of several packets), held in the jitter buffer, decoded.
      [r.browser, r.browserValue(
        ms(assembly == null ? null : assembly * 1000),
        ms(buffered == null ? null : buffered * 1000),
        ms(decoding == null ? null : decoding * 1000))],
      [r.lost, r.lostValue(inbound.packetsLost || 0, inbound.pliCount || 0, inbound.freezeCount || 0)],
      [r.jitter, ms((inbound.jitter || 0) * 1000)],
      [r.sound, soundTech],
    ]);
  },
};
setInterval(() => quality.sample().catch(() => {}), 1000);

// ---------------------------------------------------------------------------------------------
// The camera, on demand: the button shows it in the guest, which opens it only when an
// application uses it; it then goes as H.264 on the track the server names.
// CameraMessage: announce = 1, remove = 2, control_value = 3 (to the server); added = 4,
// start = 5, stop = 6, set_control = 7 (from the server).
const camButton = $("cam");
if (shadow) camButton.hidden = true;
const camera = {
  channel: null, announced: false, formats: [], controls: [], track: null, sender: null,
  label() {
    camButton.classList.toggle("off", !this.announced);
    camButton.classList.toggle("on", this.announced && !this.track);
    camButton.classList.toggle("live", this.announced && !!this.track);
    tip("cam", !this.announced ? T.camOff : this.track ? T.camLive : T.camShown);
  },
  // Stop sending the camera; `announced` false when the guest no longer has it.
  async close() {
    await this.sender?.replaceTrack(null).catch(() => {});
    this.track?.stop();
    this.track = null;
    this.label();
  },
  // The connection ended: the guest's camera goes with it; the button shows it again.
  reset() {
    this.track?.stop();
    Object.assign(this, { channel: null, announced: false, track: null, sender: null });
    this.label();
  },
};
camera.label();
// The browser's camera settings, as MS-RDPECAM numbers them: set 1 CameraControl, 2
// VideoProcAmp; `mode` is the setting that switches it to automatic. `unit`: how the protocol
// measures it, in Windows' units (KS), from the browser's (W3C Image Capture): exposure in
// log2 seconds from 100 µs, pan and tilt in degrees from arc seconds; the rest as the browser
// has it, white balance in kelvins on both sides.
const CAMERA_CONTROLS = [
  { set: 2, property: 2, key: "brightness" },
  { set: 2, property: 3, key: "contrast" },
  { set: 2, property: 5, key: "colorTemperature", mode: "whiteBalanceMode" },
  { set: 1, property: 1, key: "exposureTime", mode: "exposureMode", unit: "log2" },
  { set: 1, property: 2, key: "focusDistance", mode: "focusMode" },
  { set: 1, property: 3, key: "pan", unit: "arcsec" },
  { set: 1, property: 5, key: "tilt", unit: "arcsec" },
  { set: 1, property: 6, key: "zoom" },
];
// A setting's conversions between the browser's value and the protocol's integer, both within
// the browser's range: `to` an integer, `from` a value the browser takes back, `step` the
// protocol's (at least 1).
function cameraUnit(unit, range) {
  const clamp = (x) => Math.min(range.max, Math.max(range.min, x));
  if (unit === "log2") {
    // 2^v seconds = 10000 * 2^v units of 100 µs.
    return { to: (x) => Math.round(Math.log2(Math.max(clamp(x), 1e-6) / 10000)),
      from: (v) => clamp(10000 * 2 ** v), step: 1 };
  }
  if (unit === "arcsec") {
    return { to: (x) => Math.round(clamp(x) / 3600), from: (v) => clamp(v * 3600),
      step: Math.max(1, Math.round((range.step || 3600) / 3600)) };
  }
  // A fraction of a step in integers: scaled.
  const scale = range.step && range.step < 1 ? Math.min(1000, Math.round(1 / range.step)) : 1;
  return { to: (x) => Math.round(clamp(x) * scale), from: (v) => clamp(v / scale),
    step: Math.max(1, Math.round((range.step || 1) * scale)) };
}
const camSend = (field, build) => {
  if (camera.channel?.readyState === "open") camera.channel.send(new Uint8Array(pb.message((o) => pb.bytes(o, field, pb.message(build)))));
};
// Pan, tilt and zoom are the track's only if asked for when it opens (W3C Image Capture: the
// camera permission with panTiltZoom); a camera without them opens all the same.
const CAMERA_PTZ = { pan: true, tilt: true, zoom: true };
// What the camera can do: the usual sizes it reaches, at up to 30 frames a second, and the
// settings the browser exposes, as the protocol measures them (`cameraUnit`).
async function cameraProbe() {
  const stream = await navigator.mediaDevices.getUserMedia({ video: CAMERA_PTZ });
  const track = stream.getVideoTracks()[0];
  const caps = track.getCapabilities ? track.getCapabilities() : {};
  const settings = track.getSettings();
  const fps = Math.max(1, Math.min(30, Math.floor(caps.frameRate?.max || 30)));
  const sizes = [[3840, 2160], [1920, 1080], [1280, 720], [640, 480], [320, 240]]
    .filter(([w, h]) => w <= (caps.width?.max || settings.width) && h <= (caps.height?.max || settings.height));
  camera.formats = sizes.map(([width, height]) => ({ width, height, fps }));
  camera.controls = [];
  for (const c of CAMERA_CONTROLS) {
    const range = caps[c.key];
    if (!range || range.max === undefined) continue;
    const unit = cameraUnit(c.unit, range);
    const modes = c.mode ? caps[c.mode] || [] : [];
    // Under an auto mode, a browser may say 0 for a value it does not measure (Chrome's
    // color temperature): the value, and default, stays within the range.
    camera.controls.push({ set: c.set, property: c.property, key: c.key, modeName: c.mode, unit,
      capabilities: 1 | (modes.includes("continuous") ? 2 : 0),
      min: unit.to(range.min), max: unit.to(range.max), step: unit.step,
      value: unit.to(settings[c.key] ?? range.min),
      mode: c.mode && settings[c.mode] === "continuous" ? 2 : 1 });
  }
  const name = track.label || "Camera";
  track.stop();
  return name;
}
function cameraControlValue(c) {
  camSend(3, (v) => { pb.uint(v, 1, 1); pb.uint(v, 2, c.set); pb.uint(v, 3, c.property); pb.uint(v, 4, c.mode); pb.int(v, 5, c.value); });
}
// Apply a setting to the open camera; the value it took comes back in `c`.
async function cameraApply(c) {
  if (!camera.track) return;
  const constraint = c.mode === 2 && c.modeName ? { [c.modeName]: "continuous" }
    : { ...(c.modeName ? { [c.modeName]: "manual" } : {}), [c.key]: c.unit.from(c.value) };
  try {
    await camera.track.applyConstraints({ advanced: [constraint] });
    const now = camera.track.getSettings()[c.key];
    if (now !== undefined) c.value = c.unit.to(now);
  } catch (e) { console.warn("camera setting", c.key, e); }
}
async function cameraMessage(bytes) {
  const message = pb.parse(bytes);
  if (message.has(4)) {
    const added = pb.parse(message.get(4)[0]);
    const error = str(added, 2);
    if (error) {
      console.warn("camera not shown:", error);
      camera.announced = false;
      camera.label();
      toast.show(T.camNotShown(error));
    }
  } else if (message.has(5)) {
    const start = pb.parse(message.get(5)[0]);
    const f = camera.formats[uint(start, 2)];
    const transceiver = pc?.getTransceivers().find((t) => t.mid === str(start, 3));
    if (!f || !transceiver) return;
    // How long each step takes, in the console: from the server's start.
    const t0 = performance.now();
    const at = (step) => console.info(`camera: ${step} after ${Math.round(performance.now() - t0)} ms`);
    at(`start ${f.width}x${f.height}@${f.fps} on ${transceiver.mid}`);
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ video: { ...CAMERA_PTZ,
        width: { ideal: f.width }, height: { ideal: f.height }, frameRate: { ideal: f.fps } } });
      at("camera open");
      camera.track?.stop();
      camera.track = stream.getVideoTracks()[0];
      camera.sender = transceiver.sender;
      // The size the guest asked for, from the first frame: by default WebRTC sends smaller
      // pictures while its bandwidth estimate ramps up, which the guest's decoder, set for
      // the format, does not take (it asks for keyframes until the size is right).
      const parameters = camera.sender.getParameters();
      parameters.degradationPreference = "maintain-resolution";
      await camera.sender.setParameters(parameters).catch((e) => console.warn("camera parameters:", e));
      await camera.sender.replaceTrack(camera.track);
      at("track on the sender");
      (async () => {
        for (let i = 0; i < 300; i++) {
          let encoded = 0, sent = 0, size = "";
          (await camera.sender.getStats()).forEach((x) => {
            if (x.type === "outbound-rtp") {
              encoded = x.framesEncoded || 0; sent = x.keyFramesEncoded || 0;
              size = `${x.frameWidth}x${x.frameHeight}`;
            }
          });
          if (encoded > 0) { at(`first frame encoded, ${size} (${sent} keyframes)`); return; }
          await new Promise((r) => setTimeout(r, 50));
        }
        at("no frame encoded in 15 s");
      })();
      for (const c of camera.controls) await cameraApply(c);
      camera.label();
    } catch (e) {
      console.warn("camera:", e);
      toast.show(T.camNone(e.message));
    }
  } else if (message.has(6)) {
    await camera.close();
  } else if (message.has(7)) {
    const v = pb.parse(message.get(7)[0]);
    const c = camera.controls.find((c) => c.set === uint(v, 2) && c.property === uint(v, 3));
    if (!c) return;
    c.mode = uint(v, 4) || 1;
    if (c.mode === 1) c.value = int(v, 5);
    await cameraApply(c);
    cameraControlValue(c);
  }
}
camButton.addEventListener("click", async () => {
  if (camera.announced) {
    camSend(2, (r) => pb.uint(r, 1, 1));
    camera.announced = false;
    await camera.close();
    return;
  }
  try {
    const name = await cameraProbe();
    camSend(1, (a) => {
      pb.uint(a, 1, 1);
      pb.string(a, 2, name);
      for (const f of camera.formats) pb.bytes(a, 3, pb.message((m) => { pb.uint(m, 1, f.width); pb.uint(m, 2, f.height); pb.uint(m, 3, f.fps); pb.uint(m, 4, 1); }));
      for (const c of camera.controls) pb.bytes(a, 4, pb.message((m) => {
        pb.uint(m, 1, c.set); pb.uint(m, 2, c.property); pb.uint(m, 3, c.capabilities);
        pb.int(m, 4, c.min); pb.int(m, 5, c.max); pb.int(m, 6, c.step); pb.int(m, 7, c.value);
        pb.uint(m, 8, c.mode); pb.int(m, 9, c.value);
      }));
    });
    camera.announced = true;
    camera.label();
  } catch (e) {
    console.warn("camera:", e);
    toast.show(T.camNone(e.message));
  }
});
// ---------------------------------------------------------------------------------------------
// All monitors, in browsers that place windows on them (the Window Management API: Chrome and
// Edge): the guest gets one screen per monitor of this computer, at its size and place, as with
// the native client. This page shows the first screen full screen on its monitor; a window it
// opens on each other monitor shows the next screen, full screen after a click in it (browsers
// want one per window). Closing one of these windows, or leaving full screen here, goes back to
// one screen in this window. While full screen, every key goes to the guest: holding Esc leaves.
const screensButton = document.getElementById("screens");
const screens = {
  // The tracks of the guest's screens, in screen order.
  transceivers: [],
  // The layout asked of the guest while on all monitors; null otherwise.
  monitors: null,
  // The monitors, in screen order: this page's first.
  order: [],
  details: null,
  poll: null,
  offered() {
    screensButton.hidden = shadow || !("getScreenDetails" in window) || this.transceivers.length < 2;
    this.label();
  },
  async start() {
    if (!this.monitors) {
      try {
        this.details ??= await window.getScreenDetails();
      } catch (e) {
        toast.show(T.screensUnavailable(e.message));
        return;
      }
      const here = this.details.currentScreen;
      const others = this.details.screens.filter((m) => m !== here)
        .sort((a, b) => a.left - b.left || a.top - b.top);
      this.order = [here, ...others].slice(0, this.transceivers.length);
      if (this.order.length < 2) {
        toast.show(T.screensOne);
        return;
      }
      try {
        await document.documentElement.requestFullscreen({ screen: here });
      } catch (e) {
        // The permission prompt can outlast the click: the next one goes on.
        console.warn("full screen:", e);
        toast.show(T.screensAgain);
        return;
      }
      this.monitors = monitorsOf(this.order);
      this.details.addEventListener("screenschange", () => this.stop(), { once: true });
      navigator.keyboard?.lock?.().catch(() => {});
      this.poll = setInterval(() => { if (views.some((v) => v.win.closed)) this.stop(); }, 500);
      control.layout();
    }
    // A browser may open one window per click: the button then opens the next.
    while (views.length < this.order.length && this.open(views.length));
    this.label();
    if (views.length < this.order.length) toast.show(T.screensOpen(views.length + 1));
  },
  // Open the window of screen `i` on its monitor. False if the browser refused.
  open(i) {
    const m = this.order[i];
    const win = window.open("", `screen-${i}`,
      `popup,left=${m.availLeft},top=${m.availTop},width=${m.availWidth},height=${m.availHeight}`);
    if (!win) return false;
    // The first document of a new window has no doctype, and renders in quirks mode: a
    // standards-mode one instead, as this page, which the same styles fit to the window.
    const doc = win.document;
    doc.open();
    doc.write("<!doctype html><html><head></head><body></body></html>");
    doc.close();
    doc.title = T.screenTitle(vmName || T.console, i + 1);
    // Styled through the elements' properties: the page's Content-Security-Policy, which the
    // window inherits, allows no inline <style>, and the window has no stylesheet of its own.
    const css = (element, properties) => Object.assign(element.style, properties);
    const bar = { padding: "8px 14px", border: "0", borderRadius: "8px", background: "#4f8ef7",
                  color: "#fff", font: "inherit", fontWeight: "500", cursor: "pointer",
                  boxShadow: "0 10px 30px rgba(0, 0, 0, .45)" };
    css(doc.documentElement, { height: "100%" });
    css(doc.body, { margin: "0", height: "100%", overflow: "hidden", background: "#000", color: "#ececf0",
                    font: '13px/1.45 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif' });
    const videoElement = doc.createElement("video");
    videoElement.autoplay = videoElement.muted = videoElement.playsInline = true;
    css(videoElement, { width: "100%", height: "100%", objectFit: "contain", display: "block" });
    const cursorElement = doc.createElement("img");
    cursorElement.alt = "";
    css(cursorElement, { position: "fixed", pointerEvents: "none", display: "none" });
    const full = doc.createElement("button");
    full.type = "button";
    full.textContent = T.fullScreen;
    css(full, { ...bar, position: "fixed", top: "12px", left: "50%", transform: "translateX(-50%)" });
    // Full screen on a click in the window: the click on this page's button has opened the
    // window, and a browser hands a click on to another window only while it is unused
    // (capability delegation, tried: NotAllowedError). Chrome goes full screen without a click
    // for the sites its AutomaticFullscreenAllowedForUrls policy names: tried when the window
    // opens.
    const goFull = () => doc.documentElement.requestFullscreen()
      .then(() => win.navigator.keyboard?.lock?.());
    full.addEventListener("click", () => {
      full.blur();
      goFull().catch((e) => console.warn("full screen:", e));
    });
    doc.addEventListener("fullscreenchange", () => { full.hidden = !!doc.fullscreenElement; });
    doc.body.append(videoElement, cursorElement, full);
    videoElement.srcObject = new MediaStream([this.transceivers[i].receiver.track]);
    videoElement.play().catch(() => {});
    win.addEventListener("focus", () => clip.focused());
    const v = view(i, win, videoElement, cursorElement);
    views.push(v);
    listen(v);
    pointer.draw();
    goFull().catch((e) => console.info(`screen ${i + 1}: full screen on a click (${e.name})`));
    return true;
  },
  stop() {
    if (!this.monitors) return;
    this.monitors = null;
    clearInterval(this.poll);
    for (const v of views.splice(1)) if (!v.win.closed) v.win.close();
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    navigator.keyboard?.unlock?.();
    input.releaseAll();
    control.layout();
    control.videoPause();
    this.label();
  },
  label() {
    screensButton.classList.toggle("on", !!this.monitors);
    tip("screens", !this.monitors ? T.screensStart
      : views.length < this.order.length ? T.screensOpen(views.length + 1) : T.screensStop);
  },
};
// The monitors' layout in device pixels, the first at 0, 0. With one scale on all, their places
// on the desktop; with different scales the browser's coordinates mix units, so the monitors go
// side by side, left to right, tops aligned.
function monitorsOf(order) {
  const size = (m) => ({
    width: Math.round(m.width * m.devicePixelRatio),
    height: Math.round(m.height * m.devicePixelRatio),
  });
  const scale = order[0].devicePixelRatio;
  if (order.every((m) => m.devicePixelRatio === scale)) {
    return order.map((m) => ({
      x: Math.round((m.left - order[0].left) * scale),
      y: Math.round((m.top - order[0].top) * scale),
      ...size(m),
    }));
  }
  const x = new Map();
  let at = 0;
  for (const m of [...order].sort((a, b) => a.left - b.left)) {
    x.set(m, at);
    at += size(m).width;
  }
  return order.map((m) => ({ x: x.get(m) - x.get(order[0]), y: 0, ...size(m) }));
}
screensButton.addEventListener("click", () => {
  if (screens.monitors && views.length >= screens.order.length) screens.stop();
  else screens.start();
});

// ---------------------------------------------------------------------------------------------
// The other tools: full screen, Ctrl+Alt+Del, the details, leaving.

// Full screen for this window; while in it, every key goes to the guest: holding Esc leaves.
$("fullscreen").addEventListener("click", () => {
  if (document.fullscreenElement) {
    document.exitFullscreen().catch(() => {});
    return;
  }
  document.documentElement.requestFullscreen()
    .then(() => navigator.keyboard?.lock?.())
    .then(() => { if (navigator.keyboard?.lock) toast.show(T.fullScreenHold); })
    .catch((e) => console.warn("full screen:", e));
});
document.addEventListener("fullscreenchange", () => {
  const full = !!document.fullscreenElement;
  $("fullscreen-path").setAttribute("d", full
    ? "M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5" : "M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5");
  tip("fullscreen", full ? T.fullScreenExit : T.fullScreen);
  $("fullscreen").querySelector(".tool-label").textContent = full ? T.windowed : T.controls.fullscreen;
  if (!card.shown()) bar.show(2500);
  if (!full) {
    navigator.keyboard?.unlock?.();
    screens.stop();
  }
});

// Ctrl+Alt+Del, which the local system keeps for itself: pressed and released in the guest.
$("cad").addEventListener("click", () => {
  const keys = [0x1d, 0x38, 0xe053];
  input.send([...keys.map((k) => ev.key(k, true)), ...keys.reverse().map((k) => ev.key(k, false))]);
  toast.show(T.cadSent, 1800);
});
for (const id of ["cad"]) if (shadow) $(id).hidden = true;

// The host offers a reset only to authorized users and when the VM supports it.
const RESET = 1;
const power = {
  offered(actions) {
    $("reset-vm").hidden = !actions.includes(RESET);
  },
  confirm() {
    // A key held now would stay pressed in the guest: the card keeps the key's release from it.
    input.releaseAll();
    card.show({ icon: "power", title: T.resetTitle, text: T.resetText, actions: [
      [T.reset, () => { card.hide(); send(powerAction(RESET)); }, true, true],
      [T.cancel, () => card.hide(), false],
    ] });
  },
  done(action, error) {
    if (action !== RESET) return;
    if (error) toast.show(T.resetFailed(error), 6000);
    else toast.show(T.resetDone);
  },
};
$("watching").hidden = !shadow;

// A shadow client asks the guest's user for control, and gives it back; the server says what came
// of it (Control).
const takeControl = {
  set(granted) {
    // Control gone, the pointer this page held goes back to the viewer, who could not even reach
    // the toolbar otherwise.
    if (!granted && pointer.locked()) document.exitPointerLock();
    // Control given, the lock keys go with the next event: those pressed meanwhile were not sent.
    if (granted && !shadowControl.granted) input.syncLocks = true;
    shadowControl.granted = granted;
    $("control").classList.toggle("on", granted || shadowControl.asking);
    tip("control", granted ? T.controlGiveBack : T.controlAsk);
    pointer.draw();
  },
  answered(granted) {
    const was = shadowControl.granted, asked = shadowControl.asking;
    shadowControl.asking = false;
    this.set(granted);
    if (granted) toast.show(T.controlGranted, 4000);
    else if (asked) toast.show(T.controlRefused, 4000);
    else if (was) toast.show(T.controlEnded, 4000);
  },
};
$("control").hidden = !shadow;
tip("control", T.controlAsk);
$("control").addEventListener("click", () => {
  if (shadowControl.granted || shadowControl.asking) {
    input.releaseAll();
    shadowControl.asking = false;
    send(controlRequest(false));
    takeControl.set(false);
  } else {
    shadowControl.asking = true;
    send(controlRequest(true));
    takeControl.set(false);
    toast.show(T.controlAsking, 4000);
  }
});

const panel = {
  toggle(open = $("panel").hidden) {
    $("panel").hidden = !open;
    $("details").classList.toggle("on", open);
    $("details").setAttribute("aria-expanded", String(open));
    if (open) { bar.show(); quality.sample().catch(() => {}); } else bar.hide();
  },
};
$("details").addEventListener("click", () => panel.toggle());
$("panel-close").addEventListener("click", () => panel.toggle(false));
$("reset-vm").addEventListener("click", () => {
  if (!$("reset-vm").hidden) power.confirm();
});
$("leave").addEventListener("click", () => {
  if (fromPortal) location.assign($("card-portal-link").href);
  else session.leave();
});

session.connect();
