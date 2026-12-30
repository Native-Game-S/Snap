using System;
using System.Windows;
using System.Windows.Media;

namespace GTA6Launcher {
    /// <summary>
    /// Hardware-composited 60fps Thanos-Snap shatter & cosmic-dust disintegration particle host
    /// for the Snap launcher centerpiece button. Pure .NET Framework 4.8 WPF (C# 5.0, zero external DLLs).
    /// Auto-unsubscribes from CompositionTarget.Rendering once the burst settles (0% idle CPU).
    /// </summary>
    internal sealed class SnapDisintegrationHost : FrameworkElement {
        private enum ParticleKind {
            Shard = 0,
            Spark = 1,
            Dust = 2
        }

        private struct Particle {
            public ParticleKind Kind;
            public double StartX;
            public double StartY;
            public double Vx;
            public double Vy;
            public double Delay;
            public double Life;
            public double Size;
            public double Angle;
            public double Spin;
            public double CurlPhase;
            public double CurlAmp;
            public double Aspect;
            public byte Tone; // 0 = titanium-gold, 1 = bright gold, 2 = plasma violet, 3 = warm ash
        }

        private struct CrackBranch {
            public Point[] Pts;
            public double Delay;
            public bool IsViolet;
        }

        private const int ShardCount = 72;
        private const int SparkCount = 110;
        private const int DustCount = 158;
        private const int TotalParticles = ShardCount + SparkCount + DustCount;
        private const double TotalDurationSec = 1.95;

        private readonly VisualCollection _visuals;
        private readonly DrawingVisual _visual;
        private Particle[] _particles;
        private CrackBranch[] _cracks;
        private double _cx = 480.0;
        private double _cy = 240.0;
        private double _radius = 94.0;
        private bool _isPlaying;
        private long _startTick;

        // Pre-frozen brushes & pens to avoid per-frame GC allocations
        private static readonly Brush[] ShardFills;
        private static readonly Pen[] ShardPens;
        private static readonly Brush[] SparkBrushes;
        private static readonly Brush[] SparkGlowBrushes;
        private static readonly Brush[] DustBrushes;
        private static readonly Pen CrackGoldPen;
        private static readonly Pen CrackVioletPen;
        private static readonly Pen ShockGoldPen;
        private static readonly Pen ShockVioletPen;
        private static readonly Brush FlashBrush;
        private static readonly Brush RibbonGlowBrush;

        static SnapDisintegrationHost() {
            ShardFills = new Brush[] {
                MakeFrozenLinear(Color.FromRgb(48, 50, 62), Color.FromRgb(18, 19, 25), 135),
                MakeFrozenLinear(Color.FromRgb(68, 56, 36), Color.FromRgb(22, 20, 24), 125),
                MakeFrozenLinear(Color.FromRgb(44, 34, 66), Color.FromRgb(16, 15, 24), 145),
                MakeFrozenLinear(Color.FromRgb(34, 36, 44), Color.FromRgb(12, 13, 18), 115)
            };
            ShardPens = new Pen[] {
                MakeFrozenPen(Color.FromArgb(220, 245, 196, 81), 1.15),
                MakeFrozenPen(Color.FromArgb(235, 252, 231, 174), 1.25),
                MakeFrozenPen(Color.FromArgb(215, 168, 85, 247), 1.15),
                MakeFrozenPen(Color.FromArgb(140, 175, 172, 188), 0.9)
            };
            SparkBrushes = new Brush[] {
                MakeFrozenSolid(Color.FromRgb(255, 248, 224)),
                MakeFrozenSolid(Color.FromRgb(245, 196, 81)),
                MakeFrozenSolid(Color.FromRgb(204, 152, 255)),
                MakeFrozenSolid(Color.FromRgb(168, 85, 247))
            };
            SparkGlowBrushes = new Brush[] {
                MakeFrozenGlow(Color.FromArgb(200, 255, 246, 210), Color.FromArgb(0, 245, 196, 81)),
                MakeFrozenGlow(Color.FromArgb(190, 245, 196, 81), Color.FromArgb(0, 201, 150, 58)),
                MakeFrozenGlow(Color.FromArgb(185, 192, 132, 252), Color.FromArgb(0, 124, 58, 237)),
                MakeFrozenGlow(Color.FromArgb(175, 168, 85, 247), Color.FromArgb(0, 88, 28, 135))
            };
            DustBrushes = new Brush[] {
                MakeFrozenSolid(Color.FromArgb(210, 250, 218, 138)),
                MakeFrozenSolid(Color.FromArgb(195, 245, 196, 81)),
                MakeFrozenSolid(Color.FromArgb(190, 178, 118, 250)),
                MakeFrozenSolid(Color.FromArgb(160, 192, 186, 204))
            };
            CrackGoldPen = MakeFrozenPen(Color.FromArgb(225, 252, 224, 146), 1.5);
            CrackVioletPen = MakeFrozenPen(Color.FromArgb(200, 176, 108, 252), 1.35);
            ShockGoldPen = MakeFrozenPen(Color.FromArgb(210, 245, 196, 81), 2.4);
            ShockVioletPen = MakeFrozenPen(Color.FromArgb(190, 168, 85, 247), 1.8);

            var fb = new RadialGradientBrush();
            fb.GradientStops.Add(new GradientStop(Color.FromArgb(245, 255, 250, 230), 0.0));
            fb.GradientStops.Add(new GradientStop(Color.FromArgb(175, 245, 196, 81), 0.34));
            fb.GradientStops.Add(new GradientStop(Color.FromArgb(85, 147, 51, 234), 0.68));
            fb.GradientStops.Add(new GradientStop(Color.FromArgb(0, 10, 8, 18), 1.0));
            fb.Freeze();
            FlashBrush = fb;

            var rg = new RadialGradientBrush();
            rg.GradientStops.Add(new GradientStop(Color.FromArgb(92, 168, 85, 247), 0.0));
            rg.GradientStops.Add(new GradientStop(Color.FromArgb(62, 245, 196, 81), 0.45));
            rg.GradientStops.Add(new GradientStop(Color.FromArgb(0, 8, 8, 14), 1.0));
            rg.Freeze();
            RibbonGlowBrush = rg;
        }

        private static SolidColorBrush MakeFrozenSolid(Color c) {
            var b = new SolidColorBrush(c);
            b.Freeze();
            return b;
        }

        private static LinearGradientBrush MakeFrozenLinear(Color a, Color b, double deg) {
            var lg = new LinearGradientBrush(a, b, deg);
            lg.Freeze();
            return lg;
        }

        private static RadialGradientBrush MakeFrozenGlow(Color inner, Color outer) {
            var rg = new RadialGradientBrush();
            rg.GradientStops.Add(new GradientStop(inner, 0.0));
            rg.GradientStops.Add(new GradientStop(Color.FromArgb((byte)(inner.A / 3), inner.R, inner.G, inner.B), 0.45));
            rg.GradientStops.Add(new GradientStop(outer, 1.0));
            rg.Freeze();
            return rg;
        }

        private static Pen MakeFrozenPen(Color c, double thickness) {
            var p = new Pen(MakeFrozenSolid(c), thickness);
            p.StartLineCap = PenLineCap.Round;
            p.EndLineCap = PenLineCap.Round;
            p.LineJoin = PenLineJoin.Round;
            p.Freeze();
            return p;
        }

        public SnapDisintegrationHost() {
            _visual = new DrawingVisual();
            _visuals = new VisualCollection(this);
            _visuals.Add(_visual);
            IsHitTestVisible = false;
        }

        protected override int VisualChildrenCount {
            get { return _visuals != null ? _visuals.Count : 0; }
        }

        protected override Visual GetVisualChild(int index) {
            return _visuals[index];
        }

        internal bool IsPlaying {
            get { return _isPlaying; }
        }

        public void Play(double centerX, double centerY, double buttonRadius) {
            StopInternal(false);
            _cx = centerX;
            _cy = centerY;
            _radius = buttonRadius;
            BuildBurstGeometry(20261230);
            _startTick = System.Diagnostics.Stopwatch.GetTimestamp();
            _isPlaying = true;
            CompositionTarget.Rendering += OnCompositionRendering;
            RenderAt(0.0);
        }

        public void RenderStaticFrame(double centerX, double centerY, double buttonRadius, double elapsedSec) {
            StopInternal(false);
            _cx = centerX;
            _cy = centerY;
            _radius = buttonRadius;
            BuildBurstGeometry(20261230);
            RenderAt(Math.Max(0.0, elapsedSec));
        }

        public void Clear() {
            StopInternal(true);
        }

        private void StopInternal(bool clearDrawing) {
            if (_isPlaying) {
                CompositionTarget.Rendering -= OnCompositionRendering;
                _isPlaying = false;
            }
            if (clearDrawing) {
                using (DrawingContext dc = _visual.RenderOpen()) {
                }
            }
        }

        private void OnCompositionRendering(object sender, EventArgs e) {
            if (!_isPlaying) return;
            long now = System.Diagnostics.Stopwatch.GetTimestamp();
            double elapsed = (double)(now - _startTick) / (double)System.Diagnostics.Stopwatch.Frequency;
            if (elapsed >= TotalDurationSec) {
                StopInternal(true);
                return;
            }
            RenderAt(elapsed);
        }

        private void BuildBurstGeometry(int seed) {
            var rng = new Random(seed);
            _particles = new Particle[TotalParticles];
            int idx = 0;

            // 1. Metallic triangular shards breaking primarily from right half & rim, sweeping leftward
            for (int i = 0; i < ShardCount; i++) {
                // Bias angular distribution toward right hemisphere (-82 deg .. +82 deg), plus rim fragments
                double ang = (i < 54)
                    ? ((rng.NextDouble() * 172.0 - 86.0) * Math.PI / 180.0)
                    : ((rng.NextDouble() * 360.0) * Math.PI / 180.0);
                double radFrac = (i % 3 == 0)
                    ? (0.82 + rng.NextDouble() * 0.24)
                    : (0.28 + Math.Sqrt(rng.NextDouble()) * 0.78);
                double px = _cx + Math.Cos(ang) * _radius * radFrac;
                double py = _cy + Math.Sin(ang) * _radius * radFrac;

                // Rightmost pieces detach first, sweeping leftward cleanly
                double rightness = Math.Max(0.0, Math.Min(1.0, (px - (_cx - _radius)) / (2.0 * _radius)));
                double delay = (1.0 - rightness) * 0.28 + rng.NextDouble() * 0.08;

                double speedX = 95.0 + rightness * 145.0 + rng.NextDouble() * 110.0;
                double speedY = -20.0 - rng.NextDouble() * 105.0 + Math.Sin(ang) * 48.0;
                double size = 3.8 + rng.NextDouble() * 8.2;

                _particles[idx++] = new Particle {
                    Kind = ParticleKind.Shard,
                    StartX = px,
                    StartY = py,
                    Vx = speedX,
                    Vy = speedY,
                    Delay = delay,
                    Life = 0.85 + rng.NextDouble() * 0.65,
                    Size = size,
                    Angle = rng.NextDouble() * Math.PI * 2.0,
                    Spin = (rng.NextDouble() * 2.0 - 1.0) * 5.2,
                    CurlPhase = rng.NextDouble() * Math.PI * 2.0,
                    CurlAmp = 10.0 + rng.NextDouble() * 22.0,
                    Aspect = 0.45 + rng.NextDouble() * 0.55,
                    Tone = (byte)(i % 5 == 0 ? 2 : (i % 3 == 0 ? 1 : 0))
                };
            }

            // 2. Radiant gold & plasma-violet sparks / embers
            for (int i = 0; i < SparkCount; i++) {
                double ang = (rng.NextDouble() * 210.0 - 105.0) * Math.PI / 180.0;
                double radFrac = 0.18 + Math.Sqrt(rng.NextDouble()) * 0.96;
                double px = _cx + Math.Cos(ang) * _radius * radFrac;
                double py = _cy + Math.Sin(ang) * _radius * radFrac;
                double rightness = Math.Max(0.0, Math.Min(1.0, (px - (_cx - _radius)) / (2.0 * _radius)));
                double delay = (1.0 - rightness) * 0.24 + rng.NextDouble() * 0.16;

                _particles[idx++] = new Particle {
                    Kind = ParticleKind.Spark,
                    StartX = px,
                    StartY = py,
                    Vx = 120.0 + rightness * 195.0 + rng.NextDouble() * 140.0,
                    Vy = -35.0 - rng.NextDouble() * 140.0 + Math.Sin(ang) * 65.0,
                    Delay = delay,
                    Life = 0.65 + rng.NextDouble() * 0.72,
                    Size = 1.6 + rng.NextDouble() * 3.4,
                    Angle = rng.NextDouble() * Math.PI * 2.0,
                    Spin = (rng.NextDouble() * 2.0 - 1.0) * 3.5,
                    CurlPhase = rng.NextDouble() * Math.PI * 2.0,
                    CurlAmp = 14.0 + rng.NextDouble() * 28.0,
                    Aspect = 1.0,
                    Tone = (byte)(i % 4)
                };
            }

            // 3. Swirling cosmic ash & dust ribbon streaming diagonally upper-right
            for (int i = 0; i < DustCount; i++) {
                double ang = (rng.NextDouble() * 190.0 - 95.0) * Math.PI / 180.0;
                double radFrac = 0.20 + Math.Sqrt(rng.NextDouble()) * 1.08;
                double px = _cx + Math.Cos(ang) * _radius * radFrac;
                double py = _cy + Math.Sin(ang) * _radius * radFrac;
                double rightness = Math.Max(0.0, Math.Min(1.0, (px - (_cx - _radius)) / (2.0 * _radius)));
                double delay = (1.0 - rightness) * 0.22 + rng.NextDouble() * 0.22;

                _particles[idx++] = new Particle {
                    Kind = ParticleKind.Dust,
                    StartX = px,
                    StartY = py,
                    Vx = 140.0 + rightness * 220.0 + rng.NextDouble() * 160.0,
                    Vy = -48.0 - rng.NextDouble() * 145.0 + Math.Sin(ang) * 36.0,
                    Delay = delay,
                    Life = 0.85 + rng.NextDouble() * 0.85,
                    Size = 1.0 + rng.NextDouble() * 2.4,
                    Angle = 0.0,
                    Spin = 0.0,
                    CurlPhase = rng.NextDouble() * Math.PI * 2.0,
                    CurlAmp = 16.0 + rng.NextDouble() * 32.0,
                    Aspect = 1.0,
                    Tone = (byte)(i % 4)
                };
            }

            // 4. Jagged fracture crack lines across right arc of the metallic rim
            _cracks = new CrackBranch[7];
            double[] baseAngles = new double[] { -68, -42, -18, 6, 30, 52, 74 };
            for (int c = 0; c < _cracks.Length; c++) {
                double a = baseAngles[c] * Math.PI / 180.0;
                var pts = new Point[4];
                double r0 = _radius * 0.70;
                for (int s = 0; s < 4; s++) {
                    double frac = (double)s / 3.0;
                    double rr = r0 + frac * (_radius * 0.42);
                    double jitter = (s == 0) ? 0.0 : ((rng.NextDouble() - 0.5) * 0.20);
                    pts[s] = new Point(_cx + Math.Cos(a + jitter) * rr, _cy + Math.Sin(a + jitter) * rr);
                }
                _cracks[c] = new CrackBranch {
                    Pts = pts,
                    Delay = 0.02 + c * 0.015,
                    IsViolet = (c % 2 == 1)
                };
            }
        }

        private void RenderAt(double t) {
            using (DrawingContext dc = _visual.RenderOpen()) {
                if (_particles == null) return;

                // A. Soft atmospheric cosmic dust stream wash drifting diagonally upper-right
                if (t >= 0.08 && t <= 1.55) {
                    double wt = (t - 0.08) / 1.47;
                    double wOp = Math.Sin(Math.Min(1.0, wt * 2.6) * Math.PI * 0.5) * (1.0 - wt * wt);
                    if (wOp > 0.01) {
                        dc.PushOpacity(wOp * 0.62);
                        double drift = t * 145.0;
                        dc.DrawEllipse(RibbonGlowBrush, null, new Point(_cx + _radius * 0.85 + drift * 0.55, _cy - drift * 0.26), 115.0 + drift * 0.32, 62.0 + drift * 0.14);
                        dc.DrawEllipse(RibbonGlowBrush, null, new Point(_cx + _radius * 1.35 + drift * 0.95, _cy - 28.0 - drift * 0.48), 95.0 + drift * 0.26, 44.0 + drift * 0.12);
                        dc.Pop();
                    }
                }

                // B. Snap Impact Flash & Dual Gold/Violet Expanding Shockwaves (0.00s .. 0.45s)
                if (t <= 0.42) {
                    double ft = t / 0.42;
                    double flashOp = Math.Pow(1.0 - ft, 2.2);
                    if (flashOp > 0.01) {
                        dc.PushOpacity(flashOp * 0.85);
                        double fr = 28.0 + ft * 155.0;
                        dc.DrawEllipse(FlashBrush, null, new Point(_cx + 14.0, _cy - 18.0), fr, fr);
                        dc.Pop();
                    }

                    double ringOp = Math.Pow(1.0 - ft, 1.5);
                    if (ringOp > 0.01) {
                        double rGold = _radius * 0.55 + ft * 175.0;
                        double rViol = _radius * 0.45 + Math.Pow(ft, 0.82) * 205.0;
                        dc.PushOpacity(ringOp * 0.78);
                        dc.DrawEllipse(null, ShockGoldPen, new Point(_cx, _cy), rGold, rGold);
                        dc.Pop();
                        dc.PushOpacity(ringOp * 0.62);
                        dc.DrawEllipse(null, ShockVioletPen, new Point(_cx, _cy), rViol, rViol);
                        dc.Pop();
                    }
                }

                // C. Glowing Fracture Cracks along right arc of breaking rim (0.02s .. 0.65s)
                if (_cracks != null && t <= 0.68) {
                    for (int c = 0; c < _cracks.Length; c++) {
                        double ct = t - _cracks[c].Delay;
                        if (ct <= 0.0 || ct > 0.60) continue;
                        double u = ct / 0.60;
                        double op = (u < 0.18) ? (u / 0.18) : (1.0 - (u - 0.18) / 0.82);
                        if (op <= 0.02) continue;
                        dc.PushOpacity(op * 0.88);
                        Pen cp = _cracks[c].IsViolet ? CrackVioletPen : CrackGoldPen;
                        Point[] pts = _cracks[c].Pts;
                        for (int s = 0; s < pts.Length - 1; s++) {
                            dc.DrawLine(cp, pts[s], pts[s + 1]);
                        }
                        dc.Pop();
                    }
                }

                // D. Render all 340 particles (Dust -> Shards -> Bright Sparks)
                for (int i = 0; i < _particles.Length; i++) {
                    Particle p = _particles[i];
                    double lt = t - p.Delay;
                    if (lt <= 0.0 || lt >= p.Life) continue;
                    double u = lt / p.Life;

                    // Ease-out burst + steady diagonal cosmic wind acceleration
                    double drag = 1.0 - Math.Exp(-lt * 2.1);
                    double windAccel = lt * lt * 75.0;
                    double curlY = Math.Sin(lt * 5.2 + p.CurlPhase) * p.CurlAmp * u;
                    double curlX = Math.Cos(lt * 3.8 + p.CurlPhase) * (p.CurlAmp * 0.35) * u;
                    double x = p.StartX + p.Vx * (drag * 0.55 + lt * 0.45) + windAccel + curlX;
                    double y = p.StartY + p.Vy * (drag * 0.60 + lt * 0.40) - windAccel * 0.42 + curlY;

                    double fadeIn = Math.Min(1.0, u / 0.08);
                    double fadeOut = Math.Pow(1.0 - u, p.Kind == ParticleKind.Shard ? 1.35 : 1.65);
                    double alpha = fadeIn * fadeOut;
                    if (alpha <= 0.015) continue;

                    if (p.Kind == ParticleKind.Dust) {
                        double r = p.Size * (1.0 - u * 0.45);
                        dc.PushOpacity(alpha * 0.82);
                        dc.DrawEllipse(DustBrushes[p.Tone], null, new Point(x, y), r, r);
                        dc.Pop();
                    } else if (p.Kind == ParticleKind.Shard) {
                        double scale = 1.0 - u * 0.32;
                        double s = p.Size * scale;
                        double ang = p.Angle + p.Spin * lt;
                        double ca = Math.Cos(ang);
                        double sa = Math.Sin(ang);

                        // Sculpted irregular triangle shard
                        Point v0 = new Point(x + ca * s, y + sa * s);
                        Point v1 = new Point(x + (-0.65 * ca - p.Aspect * sa) * s, y + (-0.65 * sa + p.Aspect * ca) * s);
                        Point v2 = new Point(x + (-0.42 * ca + 0.82 * sa) * s, y + (-0.42 * sa - 0.82 * ca) * s);

                        var geo = new StreamGeometry();
                        using (StreamGeometryContext ctx = geo.Open()) {
                            ctx.BeginFigure(v0, true, true);
                            ctx.LineTo(v1, true, false);
                            ctx.LineTo(v2, true, false);
                        }
                        geo.Freeze();

                        dc.PushOpacity(alpha * 0.96);
                        dc.DrawGeometry(ShardFills[p.Tone], ShardPens[p.Tone], geo);
                        dc.Pop();
                    } else {
                        // Soft cinematic radial ember glow + crisp luminous core star
                        double r = p.Size * (1.0 - u * 0.35);
                        dc.PushOpacity(alpha * 0.72);
                        dc.DrawEllipse(SparkGlowBrushes[p.Tone], null, new Point(x, y), r * 3.1, r * 3.1);
                        dc.Pop();

                        dc.PushOpacity(alpha);
                        var sg = new StreamGeometry();
                        using (StreamGeometryContext ctx = sg.Open()) {
                            ctx.BeginFigure(new Point(x, y - r * 1.15), true, true);
                            ctx.LineTo(new Point(x + r * 0.55, y), true, false);
                            ctx.LineTo(new Point(x, y + r * 1.15), true, false);
                            ctx.LineTo(new Point(x - r * 0.55, y), true, false);
                        }
                        sg.Freeze();
                        dc.DrawGeometry(SparkBrushes[p.Tone], null, sg);
                        dc.Pop();
                    }
                }
            }
        }
    }
}
