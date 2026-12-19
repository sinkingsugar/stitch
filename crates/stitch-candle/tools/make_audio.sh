#!/usr/bin/env bash
# Audio clips for grading: espeak-ng speech (en/it/ja) and a few sounds, as
# raw f32le mono 16 kHz (.f32). Usage: make_audio.sh <grade dir>
# (needs espeak-ng and ffmpeg).
set -euo pipefail
cd "$1"
mkdir -p audio
declare -A say=(
  [en-weather]="en|Tomorrow it will rain in the morning and clear up in the afternoon."
  [en-build]="en|The build failed because the linker ran out of memory."
  [en-dinner]="en|Let's have pizza for dinner tonight with the kids."
  [en-train]="en|The train to the airport leaves from platform four at nine thirty."
  [en-meeting]="en|The meeting has been moved to Thursday afternoon."
  [it-pasta]="it|Stasera prepariamo la pasta alla norma con le melanzane."
  [it-treno]="it|Il treno per Milano è in ritardo di venti minuti."
  [it-medico]="it|Domani devo portare la bambina dal pediatra per la febbre."
  [ja-tokyo]="ja|明日は東京で会議があります。"
  [ja-weather]="ja|今日はとても暑いので、水をたくさん飲んでください。"
  [ja-cat]="ja|うちの猫はいつも窓のそばで寝ています。"
  [en-long]="en|Memory in this system is a fold of synced facts. Each message is embedded once, stored as eight bit integers, and recalled later by meaning or by its words. Thresholds were transferred from an older model by quantiles, and every note records what recalibrating would need. This clip is long on purpose, to test a longer audio input of about twenty five seconds or so, with several sentences spoken one after the other."
)
for k in "${!say[@]}"; do
  lang="${say[$k]%%|*}"; text="${say[$k]#*|}"
  espeak-ng -v "$lang" -w "/tmp/$k.wav" "$text"
  ffmpeg -loglevel error -y -i "/tmp/$k.wav" -ac 1 -ar 16000 -f f32le "audio/speech-$k.f32"
done
# Sounds: a 440 Hz tone, white noise, a chirp, a chime, silence-ish.
ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=440:duration=3" -ac 1 -ar 16000 -f f32le audio/sound-tone440.f32
ffmpeg -loglevel error -y -f lavfi -i "anoisesrc=d=3:c=white:a=0.3" -ac 1 -ar 16000 -f f32le audio/sound-noise.f32
ffmpeg -loglevel error -y -f lavfi -i "aevalsrc='sin(2*PI*(200+400*t)*t)':d=4" -ac 1 -ar 16000 -f f32le audio/sound-chirp.f32
chime=$(ls ~/.config/google-chrome/Default/Extensions/*/*/sounds/notification.mp3 2>/dev/null | head -1 || true)
if [ -n "$chime" ]; then
  ffmpeg -loglevel error -y -i "$chime" -ac 1 -ar 16000 -f f32le audio/sound-chime.f32
fi
ffmpeg -loglevel error -y -f lavfi -i "anoisesrc=d=1.5:c=pink:a=0.01" -ac 1 -ar 16000 -f f32le audio/sound-quiet.f32
ls -la audio
