# The Blood compiler, from its release archives. Nixpkgs has no package.
#
# It hashes its own executable and refuses std-store when a byte differs, so
# patchelf is out: on Linux it needs a loader at /lib64 (nix-ld on NixOS).
{ lib, stdenv, fetchurl, makeWrapper, llvmPackages, linkFarm, musl }:
let
  version = "0.0.21";
  archives = {
    x86_64-linux = { host = "linux-x86_64"; hash = "sha256-0E2lBSYUqDXYiouPjmpJ0aA1G9uNILBCj3HTlyR6tTw="; };
    aarch64-linux = { host = "linux-arm64"; hash = "sha256-a2ThYWIYwWDk1CeIz1Wb/4gfRUtFfmDn35b2D/opiHA="; };
    aarch64-darwin = { host = "macos-arm64"; hash = "sha256-bpq0juQCu+wtIqxfz0FKsB0v5frsWlLGIE3x0pkkX1o="; };
  };
  archive = archives.${stdenv.hostPlatform.system};
  # What `blood build --target …-linux-musl` links against.
  sysroot = linkFarm "musl-sysroot" { include = "${musl.dev}/include"; lib = "${musl}/lib"; };
in
stdenv.mkDerivation {
  pname = "blood";
  inherit version;
  src = fetchurl {
    url = "https://github.com/anomalyco/blood/releases/download/v${version}/blood-${version}-${archive.host}.tar.gz";
    inherit (archive) hash;
  };
  sourceRoot = ".";
  nativeBuildInputs = [ makeWrapper ];
  dontConfigure = true;
  dontBuild = true;
  dontFixup = true;
  installPhase = ''
    mkdir -p $out/libexec/blood $out/bin
    cp -R blood blood-dev std-store $out/libexec/blood/
    makeWrapper $out/libexec/blood/blood $out/bin/blood \
      --set-default BLOOD_CC ${llvmPackages.clang}/bin/clang \
      ${lib.optionalString stdenv.hostPlatform.isLinux "--set-default BLOOD_MUSL_SYSROOT ${sysroot}"}
  '';
  meta = {
    description = "Compiler and tools for the Blood language";
    homepage = "https://blood-lang.org";
    license = lib.licenses.mit;
    mainProgram = "blood";
    platforms = lib.attrNames archives;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
