# Homebrew Formula for TseringYuu/homebrew-tap (synced with GitHub Release v0.10.0 SHA256SUMS.txt)
class Potto < Formula
  desc "Minimal zero-Node app builder and runtime (macOS, Windows & Web)"
  homepage "https://potto.aiware.store"
  version "0.10.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "3fc5fd8871995ce2b2400fd772f98bde0fedb6379cb5f7c2821f485d995de821"
    else
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "0d76ed0c04a5c7c970e2d84a9380cd214c1389b3b716564213bbb882e40849a1"
    end
  end

  def install
    bin.install "potto"
    bin.install "potto-runtime"
  end

  test do
    assert_match "potto #{version}", shell_output("#{bin}/potto --version")
    system "#{bin}/potto", "init", testpath/"demo", "--template", "minimal", "--json"
    system "#{bin}/potto", "verify", testpath/"demo", "--static-only", "--json"
  end
end
