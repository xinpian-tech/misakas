{
  lib,
  stdenvNoCC,
  makeWrapper,
  python3,
}:

stdenvNoCC.mkDerivation {
  pname = "misakas-workers";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../../workers;
    fileset = lib.fileset.unions [
      ../../workers/misaka_worker.py
      ../../workers/misaka-worker-codex
      ../../workers/misaka-worker-meka
      ../../workers/misaka-worker-agy
      ../../workers/misaka-worker-claude
      ../../workers/claude-mod
      ../../workers/test_worker_claude.py
      ../../workers/test_misaka_worker.py
    ];
  };

  nativeBuildInputs = [ makeWrapper ];
  buildInputs = [ python3 ];

  doCheck = true;
  checkPhase = ''
    runHook preCheck
    PYTHONPATH=. ${python3.interpreter} -m unittest test_misaka_worker.py test_worker_claude.py
    runHook postCheck
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p "$out/lib/misakas" "$out/bin"
    cp misaka_worker.py "$out/lib/misakas/misaka_worker.py"
    cp -r claude-mod "$out/lib/misakas/claude-mod"
    for script in misaka-worker-codex misaka-worker-meka misaka-worker-agy misaka-worker-claude; do
      install -m 0755 "$script" "$out/bin/$script"
      substituteInPlace "$out/bin/$script" \
        --replace-fail "#!/usr/bin/env python3" "#!${python3.interpreter}"
      wrapProgram "$out/bin/$script" \
        --prefix PYTHONPATH : "$out/lib/misakas"
    done
    runHook postInstall
  '';

  meta = {
    description = "Python stdlib worker adapters for Misakas";
    license = lib.licenses.agpl3Plus;
    platforms = lib.platforms.linux;
  };
}
