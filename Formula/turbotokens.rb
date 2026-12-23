class Turbotokens < Formula
  desc "Real-time token and cost telemetry for AI coding agents"
  homepage "https://github.com/commits-sh/turbotokens"
  version "1.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-arm64.tar.gz"
      sha256 "377a981e11acd0418181888a034948f6494e5758cba502d6ef18942e96a21711"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-x64.tar.gz"
      sha256 "7f47f11095a3c09e985c6f18537dd949e430ff2c7dd076e53a4e2de117220a4e"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-arm64.tar.gz"
      sha256 "c3348eae2094de5712c0549d788f7e296fcba3af1914e5452e00737e56254c0d"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-x64.tar.gz"
      sha256 "4ad10e70e61a98f06e4b485aec07d2632e2cda56768e563b06e5c1dbdf6ab39c"
    end
  end

  def install
    bin.install "turbotokens"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/turbotokens --version")
  end
end
