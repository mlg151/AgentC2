# Read actual native screenshots, not the tmux pane or webview internals.
preview_ocr() {
  local image=$1 crop=${2:-} output=${3:-txt}
  local -a region=()
  if [[ -n $crop ]]; then region=(-crop "$crop" +repage); fi
  # Jammy Tesseract 4.1 reads dark native captures as noise. Keep glyphs,
  # not dark button fills, then magnify for sparse UI and PTY segmentation.
  convert "$image" "${region[@]}" -colorspace Gray -threshold 35% -negate -resize 200% png:- |
    if [[ $output == tsv ]]; then
      tesseract stdin stdout --psm 11 tsv 2>/dev/null |
        awk 'BEGIN { FS=OFS="\t" } NR>1 { for (i=7; i<=10; i++) $i=int($i/2) } 1'
    else
      tesseract stdin stdout --psm 11 2>/dev/null
    fi
}
