class Turbotokens < Formula
  desc "Real-time token and cost telemetry for AI coding agents"
  homepage "https://github.com/commits-sh/turbotokens"
  version "1.2.1"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-arm64.tar.gz"
      sha256 "3548617ec68e96037dda20b2b2910721acffd8bf68c6f3ddce6dbb56093dc098"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-x64.tar.gz"
      sha256 "07bb3c3d93685371dd99ad7407f3792da7549bc5d6e19a8470c783c5d65eabff"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-arm64.tar.gz"
      sha256 "68a12c8b0d7727b006048777ce62bb8e9b620dc0d8bf186ebdb9d7906f3f2d6a"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-x64.tar.gz"
      sha256 "dde0c639c4b5bbf1eab47b168c8518575e10e85c5e7e2bd6f78a50c7e11022b0"
    end
  end

  def install
    bin.install "turbotokens"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/turbotokens --version")
  end
end
