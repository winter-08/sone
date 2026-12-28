# SONE as an installable app (`nix profile install .#sone`).
# Same runtime as shell.nix + wrap.sh, but built from the committed sources by Nix.
{
  lib,
  craneLib,
  rustToolchain,
  makeBinaryWrapper,
  copyDesktopItems,
  makeDesktopItem,
  pkg-config,
  gst_all_1,
  glib,
  glib-networking,
  openssl,
  alsa-lib,
  dbus,
  wayland,
  libxkbcommon,
  vulkan-loader,
  libGL,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  fontconfig,
  freetype,
  src,
}:

let
  # hlsdemux2 aborts when a music video closes mid-download in GStreamer 1.28.7 (see shell.nix).
  good = gst_all_1.gst-plugins-good.overrideAttrs (o: {
    patches = (o.patches or [ ]) ++ [ ./patches/gst-adaptivedemux2-stop-context.patch ];
  });
  gst = with gst_all_1; [ gstreamer gst-plugins-base good gst-plugins-bad gst-libav ];
  # Opened with dlopen by Rune (winit, wgpu, font loading), so they are added to RUNPATH in
  # postFixup (after shrink-rpath) instead of polluting LD_LIBRARY_PATH for child processes.
  dlopenLibs = [ wayland libxkbcommon vulkan-loader libGL libx11 libxcursor libxi libxrandr fontconfig freetype ];
  runtime = dlopenLibs ++ [ alsa-lib dbus ];
  appId = "sone";
  icons = src + "/core/icons";
  # Shared by the two derivations below. crane (not buildRustPackage) so the ~480 dependency
  # crates build once, in `sone-deps`, and a change to this crate or the backend recompiles
  # only those two. It vendors each source into its own directory, which also copes with Rune
  # building its own tiny-skia-path 0.11.4 beside resvg's crates.io copy, and needs no hash:
  # everything is pinned by Cargo.lock.
  common = {
    pname = "sone";
    version = (lib.importTOML ./Cargo.toml).package.version;

    # Only what the build reads: this crate and the SONE backend it links (no target/ dirs).
    src = lib.fileset.toSource {
      root = src;
      fileset = lib.fileset.difference
        (lib.fileset.unions [ (src + "/rune-app") (src + "/core") ])
        (lib.fileset.unions [
          (lib.fileset.maybeMissing (src + "/rune-app/target"))
          (lib.fileset.maybeMissing (src + "/core/target"))
        ]);
    };
    # The crate is not at the source root.
    cargoToml = ./Cargo.toml;
    cargoLock = ./Cargo.lock;
    # Rune is the one git dependency. With its hash here it is fetched like any other source;
    # without, Nix would clone it with the user's own git at evaluation time. Update the hash
    # when the Rune rev in Cargo.toml changes (a wrong one fails with the right one in "got:").
    cargoVendorDir = craneLib.vendorCargoDeps {
      cargoLock = ./Cargo.lock;
      outputHashes = {
        "git+https://github.com/anomalyco/rune?rev=f54cbcfa84d995d339c243a579218f5062c940b5#f54cbcfa84d995d339c243a579218f5062c940b5" =
          "sha256-TMvYkPdtp3eIU/CnQyH+diMgS/bhhHlK/zehdvYTcAU=";
      };
      # Rune vendors published crates (vendor/winit and others) with the Cargo.toml.orig that
      # `cargo package` left in them, and crane packages each crate again, which refuses that
      # reserved name. rune-text also includes Inter TTFs via `../../../rune/assets/`, which
      # resolves to `../../../rune-0.0.1/assets/` once crane splits the git checkout per crate.
      overrideVendorGitCheckout = _: drv: drv.overrideAttrs (o: {
        postPatch = (o.postPatch or "") + ''
          find . -name Cargo.toml.orig -delete
          find . -path '*/fonts/default_fonts.rs' -exec sed -i 's|\.\./\.\./\.\./rune/assets/|../../../rune-0.0.1/assets/|g' {} +
        '';
      });
    };
    postUnpack = ''
      cd $sourceRoot/rune-app
      sourceRoot="."
    '';
    strictDeps = true;

    nativeBuildInputs = [ pkg-config makeBinaryWrapper copyDesktopItems ];
    buildInputs = runtime ++ gst ++ [ openssl glib ];

    # Some tests initialize GStreamer / headless Rune outside the Nix sandbox.
    doCheck = false;
  };
  cargoArtifacts = craneLib.buildDepsOnly common;
in
craneLib.buildPackage (common // {
  inherit cargoArtifacts;

  env = {
    SONE_RUNE_APP_ID = appId;
  };

  postInstall = ''
    mv $out/bin/sone-rune $out/bin/sone
    for s in 32x32 64x64 128x128; do
      install -Dm644 ${icons}/$s.png $out/share/icons/hicolor/$s/apps/${appId}.png
    done
    install -Dm644 ${icons}/128x128@2x.png $out/share/icons/hicolor/256x256/apps/${appId}.png
  '';

  # Bake dlopen'd libraries (and /run/opengl-driver/lib last) into ELF RUNPATH after
  # fixupPhase's shrink-rpath so nixpkgs libs never leak into LD_LIBRARY_PATH for child
  # processes (xdg-open, pactl, xdg-mime). Keep only /run/opengl-driver/lib suffixed on
  # LD_LIBRARY_PATH so GStreamer's libgstnvcodec/libgstcuda can still dlopen host CUDA/NVDEC
  # when SONE_VIDEO_HW=1 (DT_RUNPATH is not transitive into loaded plugins).
  postFixup = ''
    patchelf --add-rpath "${lib.makeLibraryPath dlopenLibs}:/run/opengl-driver/lib" "$out/bin/sone"
    wrapProgram "$out/bin/sone" \
      --suffix LD_LIBRARY_PATH : /run/opengl-driver/lib \
      --set GST_PLUGIN_SYSTEM_PATH_1_0 ${lib.makeSearchPath "lib/gstreamer-1.0" (map lib.getLib gst)} \
      --prefix GIO_EXTRA_MODULES : ${glib-networking}/lib/gio/modules
  '';

  desktopItems = [
    (makeDesktopItem {
      name = appId;
      desktopName = "SONE";
      genericName = "TIDAL player";
      comment = "Native client for TIDAL";
      # %u: a tidal:// link the desktop opens with it (a running instance takes it, shell.rs)
      exec = "sone %u";
      icon = appId;
      startupWMClass = appId;
      categories = [ "Audio" "AudioVideo" "Player" ];
      mimeTypes = [ "x-scheme-handler/tidal" ];
    })
  ];

  passthru = {
    inherit cargoArtifacts rustToolchain;
    inherit (common) cargoVendorDir;
    buildCache = [
      cargoArtifacts
      common.cargoVendorDir
      rustToolchain
    ];
  };

  meta = {
    description = "SONE (TIDAL client) with a native Rune UI";
    license = lib.licenses.gpl3Only;
    mainProgram = "sone";
    platforms = [ "x86_64-linux" ];
  };
})
