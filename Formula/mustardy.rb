class Mustardy < Formula
  desc "Fast offline CLI & agent tool that trims silences from video & audio"
  homepage "https://mustardy.com"
  version "0.3.0"
  license "MIT"

  depends_on "ffmpeg"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/noemit/mustardy/releases/download/v#{version}/mustardy-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "a575896980b6bc11334b5636cde1853898e557d11dfc8a14972c1b067c4f07f3"
    else
      url "https://github.com/noemit/mustardy/releases/download/v#{version}/mustardy-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "a736ec6efc4f6d384c6882526b0b129dc92f8f22d121d7ec12193346d5161d19"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/noemit/mustardy/releases/download/v#{version}/mustardy-v#{version}-aarch64-unknown-linux-musl.tar.gz"
      sha256 "b0eca002680c21409614e55fcffaa5b8d7c185fdad35a6ab91a882c86a62ca23"
    else
      url "https://github.com/noemit/mustardy/releases/download/v#{version}/mustardy-v#{version}-x86_64-unknown-linux-musl.tar.gz"
      sha256 "7f9125ab70ef41047346a771c65e6ab8fd4541b60001fc9fe03a74c6f71f27e1"
    end
  end

  head "https://github.com/noemit/mustardy.git", branch: "main"

  def install
    if build.head?
      system "cargo", "install", *std_cargo_args
    else
      bin.install "mustardy"
    end
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/mustardy --version")
  end
end
