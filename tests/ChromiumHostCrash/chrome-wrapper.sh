#!/bin/sh
# Keep the shell alive as the Engine's direct child while Chrome is one generation further down.
/opt/full-chrome/chrome "$@" &
wait "$!"
