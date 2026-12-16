class Turbotokens < Formula
  desc "Real-time token and cost telemetry for AI coding agents"
  homepage "https://github.com/commits-sh/turbotokens"
  version "1.4.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-arm64.tar.gz"
      sha256 "81c9d89164a915820bf05fb837ac9e74b8da5bb0856b12879e1f8b87b8a10aa9"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-x64.tar.gz"
      sha256 "dec53573638e862deed22df6cc5670bd8cbc1f3a0a726b3d8ff26746d1712448"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-arm64.tar.gz"
      sha256 "a54874b7d210dda48789f6ecee01e0206b4c715aa252eeb8dd301c26e54cca2a"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-x64.tar.gz"
      sha256 "22967f28cce61ddf45a1d5e96c9fd1c5e2510e8d75626af0fc9d4405309daacb"
    end
  end

  def install
    bin.install "turbotokens"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/turbotokens --version")
  end
end
