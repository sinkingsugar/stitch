#!/usr/bin/env bash
# Public test images for grading (Wikipedia page images, 960 px) and a few
# synthetic ones (tiny, banner, tall strip, GIF), into <dir>/images, with
# the captions for cross-modal retrieval copied to <dir>/captions.json.
# Usage: fetch_images.sh <grade dir>   (needs curl, python3, ImageMagick)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
dir="$1"
mkdir -p "$dir/images"
cd "$dir/images"
for t in Cat Dog Pizza Mount_Fuji Bicycle Violin Sushi Colosseum Lion Sunflower Aurora Espresso Laptop Elephant Lighthouse Hot_air_balloon Tokyo_Tower Milan_Cathedral Strawberry Snowboarding Rice_paddy Grand_piano Container_ship; do
  u=$(curl -s -A "stitch-candle-grade/0.1" "https://en.wikipedia.org/api/rest_v1/page/summary/$t" |
    python3 -c "import sys,json; d=json.load(sys.stdin); print(d.get('thumbnail',{}).get('source','').split('?')[0])")
  [ -n "$u" ] || continue
  ext="${u##*.}"
  big=$(echo "$u" | sed -E 's#/([0-9]+)px-#/960px-#')
  curl -s -L -A "stitch-candle-grade/0.1" -o "wiki-$t.$ext" "$big"
  file "wiki-$t.$ext" | grep -q image || curl -s -L -A "stitch-candle-grade/0.1" -o "wiki-$t.$ext" "$u"
done
im=magick
command -v magick >/dev/null || im=convert
$im -size 64x64 gradient:red-blue synth-tiny.png
$im -size 2000x120 -background white -fill black -pointsize 60 label:"ERROR: build failed at step 3 (exit 101)" synth-banner.png
$im -size 300x1800 gradient:green-yellow synth-tall.png
$im wiki-Cat.jpg synth-cat.gif
cp "$here/../data/captions.json" "$dir/captions.json"
ls
