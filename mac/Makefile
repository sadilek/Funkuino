# Build Funkuino.app.
#
# Deliberately a Makefile and not an .xcodeproj: the app is one Swift file
# around the `funkuino` program, and a bundle is just a directory. This
# keeps the build readable, diffable and runnable from a terminal — and the
# signing/notarisation steps stay visible instead of hiding in project settings.
#
#   make            # unsigned bundle (development)
#   make sign       # + Developer ID signature       (needs DEV_ID)
#   make notarize   # + notarisation & stapling      (needs NOTARY_PROFILE)
#   make dmg        # + a distributable disk image
#
# Configuration comes from the environment or `make VAR=…`:
#   DEV_ID          "Developer ID Application: NAME (TEAMID)"
#   NOTARY_PROFILE  keychain profile from `xcrun notarytool store-credentials`

APP_NAME    := Funkuino
BUNDLE_ID   := de.sadilek.funkuino
MIN_MACOS   := 14.0
ARCH        := $(shell uname -m)

HERE        := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))
CODE_ROOT   := $(patsubst %/,%,$(dir $(patsubst %/,%,$(HERE))))
# One version for the app and the wheel — Cargo.toml owns it, so a release cannot
# ship a DMG and a wheel that disagree about what they are.
VERSION     := $(shell sed -n 's/^version = "\(.*\)"/\1/p' $(CODE_ROOT)/Cargo.toml | head -1)
BUILD       := $(HERE)build
APP         := $(BUILD)/$(APP_NAME).app
# The bundle is a directory, and a directory's mtime does not move when files
# inside it are rewritten — making it the target let edited sources go
# unnoticed. Depend on a stamp file instead.
STAMP       := $(BUILD)/.app.stamp
CONTENTS    := $(APP)/Contents
# The architecture is in the name: an Intel build is a separate file rather than
# a replacement.
DMG         := $(BUILD)/$(APP_NAME)-$(VERSION)-$(ARCH).dmg

SOURCES     := $(wildcard $(HERE)$(APP_NAME)/*.swift)
PROGRAM     := $(CODE_ROOT)/target/release/funkuino
FFMPEG      := $(BUILD)/ffmpeg
YTDLP       := $(BUILD)/yt-dlp
ICON        := $(HERE)$(APP_NAME).icns
CARGO       := $(shell command -v cargo || echo $(HOME)/.cargo/bin/cargo)

DEV_ID         ?=
NOTARY_PROFILE ?=

.PHONY: all clean distclean run sign notarize dmg icon program ffmpeg yt-dlp release

all: $(STAMP)

$(ICON): $(CODE_ROOT)/dev/src/icon.rs
	cd "$(CODE_ROOT)" && $(CARGO) run -q -p funkuino-dev -- icon "$(ICON)"

icon: $(ICON)

# Cargo knows whether anything changed; the file's time then tells make.
program:
	cd "$(CODE_ROOT)" && MACOSX_DEPLOYMENT_TARGET=$(MIN_MACOS) $(CARGO) build --release

$(PROGRAM): program ;

# Pinned and kept — `make clean` leaves it.
$(YTDLP): $(HERE)ytdlp.sh
	rm -rf "$(YTDLP)"
	$(HERE)ytdlp.sh "$(YTDLP)"

yt-dlp: $(YTDLP)

# ~8 MB, built from source: there is no official macOS binary, and Homebrew's is
# dynamically linked against 25 libraries and GPL-configured. See mac/ffmpeg.sh.
$(FFMPEG):
	$(HERE)ffmpeg.sh "$(FFMPEG)"

ffmpeg: $(FFMPEG)

# One architecture, not universal, because ffmpeg is built for this machine. An
# Intel build is the same `make release` run on an Intel Mac.
#
# Everything we start sits in Resources/bin, which the shell puts first on PATH:
# funkuino, ffmpeg, ffprobe, and yt-dlp with its _internal folder.
$(STAMP): $(SOURCES) $(ICON) $(PROGRAM) $(FFMPEG) $(YTDLP) $(HERE)Info.plist.in $(MAKEFILE_LIST)
	rm -rf "$(APP)"
	mkdir -p "$(CONTENTS)/MacOS" "$(CONTENTS)/Resources"
	swiftc -O -parse-as-library -target $(ARCH)-apple-macos$(MIN_MACOS) \
	    -o "$(CONTENTS)/MacOS/$(APP_NAME)" $(SOURCES)
	cp "$(ICON)" "$(CONTENTS)/Resources/$(APP_NAME).icns"
	mkdir "$(CONTENTS)/Resources/bin"
	cp "$(PROGRAM)" "$(FFMPEG)/ffmpeg" "$(FFMPEG)/ffprobe" "$(CONTENTS)/Resources/bin/"
	cp -R "$(YTDLP)/" "$(CONTENTS)/Resources/bin/"
	sed -e 's/@NAME@/$(APP_NAME)/; s/@BUNDLE_ID@/$(BUNDLE_ID)/' \
	    -e 's/@VERSION@/$(VERSION)/; s/@MIN_MACOS@/$(MIN_MACOS)/' \
	    "$(HERE)Info.plist.in" > "$(CONTENTS)/Info.plist"
	plutil -lint -s "$(CONTENTS)/Info.plist"
	@touch "$(STAMP)"
	@echo "built $(APP)"

run: $(STAMP)
	open "$(APP)"

# Every embedded binary needs its own signature, inside-out, before the bundle
# itself.
sign: $(STAMP)
	@test -n "$(DEV_ID)" || { echo "DEV_ID is not set"; exit 1; }
	# Batched, not one codesign per file: yt-dlp brings dozens of .so files and
	# every invocation costs a timestamp round-trip to Apple.
	find "$(CONTENTS)" \( -name '*.dylib' -o -name '*.so' -o -perm -111 -type f \) \
	    ! -path "$(CONTENTS)/MacOS/$(APP_NAME)" -print0 \
	  | xargs -0 codesign --force --timestamp --options runtime --sign "$(DEV_ID)"
	codesign --force --timestamp --options runtime \
	    --entitlements "$(HERE)$(APP_NAME).entitlements" \
	    --sign "$(DEV_ID)" "$(APP)"
	codesign --verify --deep --strict --verbose=2 "$(APP)"

notarize: sign
	@test -n "$(NOTARY_PROFILE)" || { echo "NOTARY_PROFILE is not set"; exit 1; }
	ditto -c -k --keepParent "$(APP)" "$(BUILD)/$(APP_NAME).zip"
	xcrun notarytool submit "$(BUILD)/$(APP_NAME).zip" \
	    --keychain-profile "$(NOTARY_PROFILE)" --wait
	for i in 1 2 3 4 5 6; do \
	    xcrun stapler staple "$(APP)" && break || { echo "ticket not ready, waiting…"; sleep 30; }; \
	done
	spctl --assess --type execute --verbose=4 "$(APP)"

dmg: $(STAMP)
	rm -f "$(DMG)"
	hdiutil create -volname "$(APP_NAME)" -srcfolder "$(APP)" -ov -format UDZO "$(DMG)"
	@echo "wrote $(DMG)"

# The whole distribution path in one go. The disk image is notarised too, not
# just the app inside it: Gatekeeper checks what the user actually downloaded.
# Stapling is retried because Apple's ticket service can lag behind its own
# "Accepted" by minutes — an unstapled build still passes, but only online.
release: notarize
	$(MAKE) dmg
	# The disk image needs its own signature: notarising an unsigned one leaves
	# Gatekeeper with "no usable signature" for the very file people download.
	codesign --force --timestamp --sign "$(DEV_ID)" "$(DMG)"
	xcrun notarytool submit "$(DMG)" --keychain-profile "$(NOTARY_PROFILE)" --wait
	for i in 1 2 3 4 5 6; do \
	    xcrun stapler staple "$(DMG)" && break || { echo "ticket not ready, waiting…"; sleep 30; }; \
	done
	xcrun stapler validate "$(DMG)"
	@echo
	@echo "Ready to hand out: $(DMG)"

# Keeps ffmpeg and yt-dlp: rebuilding those means downloads and a from-source
# build.
clean:
	rm -rf "$(APP)" "$(STAMP)" "$(BUILD)"/*.dmg "$(BUILD)"/*.zip "$(ICON)"

distclean:
	rm -rf "$(BUILD)" "$(ICON)"
