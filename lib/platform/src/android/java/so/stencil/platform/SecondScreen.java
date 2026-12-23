package so.stencil.platform;

import android.app.Activity;
import android.app.Presentation;
import android.content.Context;
import android.content.pm.ApplicationInfo;
import android.graphics.Color;
import android.graphics.Rect;
import android.graphics.drawable.ColorDrawable;
import android.hardware.display.DisplayManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.InputDevice;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import java.util.Arrays;
import java.util.Collections;

/**
 * The device's other built-in screen (a handheld with two): finds it, tells native code
 * its size, and shows native code's window there while the activity is on screen
 * (second.rs). UI thread only.
 */
final class SecondScreen implements DisplayManager.DisplayListener {
    private static final String TAG = "stencil";
    // DisplayManager.DISPLAY_CATEGORY_BUILT_IN_DISPLAYS, a constant since Android 16.
    private static final String CATEGORY_BUILT_IN =
            "android.hardware.display.category.BUILT_IN_DISPLAYS";
    // How long after the system took the panel away it is shown again.
    private static final long SHOW_AGAIN_MS = 250;
    // How long the focus may take from one of the app's two windows to the other.
    private static final long FOCUS_MOVES_MS = 200;
    // What nativeSecondAxes gets, in its order (second.rs).
    private static final int[] AXES = {
        MotionEvent.AXIS_X, MotionEvent.AXIS_Y, MotionEvent.AXIS_Z, MotionEvent.AXIS_RZ,
        MotionEvent.AXIS_HAT_X, MotionEvent.AXIS_HAT_Y, MotionEvent.AXIS_LTRIGGER,
        MotionEvent.AXIS_BRAKE, MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_GAS,
    };

    private final StencilActivity activity;
    private final DisplayManager manager;
    private final Handler handler = new Handler(Looper.getMainLooper());
    // Native code has a window open there.
    private boolean open;
    // The activity is started: its windows show.
    private boolean visible;
    // The activity's window has the focus.
    private boolean activityFocus;
    private final Runnable focusLost;
    private Panel panel;
    // The screen as native code last heard of it: width, height, dpi, refresh rate.
    private float[] told;

    SecondScreen(StencilActivity activity, boolean visible) {
        this.activity = activity;
        this.visible = visible;
        activityFocus = activity.hasWindowFocus();
        focusLost = () -> activity.tellFocus(false);
        manager = (DisplayManager) activity.getSystemService(Context.DISPLAY_SERVICE);
        manager.registerDisplayListener(this, handler);
        report();
    }

    /** Native code opened (or closed) its window for the screen. */
    void setOpen(boolean open) {
        this.open = open;
        update();
    }

    /** The activity started or stopped. */
    void setVisible(boolean visible) {
        this.visible = visible;
        update();
    }

    /**
     * The activity's window got the focus, or lost it. Some systems move the focus to the
     * screen touched last; the panel takes it then, and native code gets its keys and
     * controller buttons all the same. Where the focus stays put, the panel leaves it
     * there, so that touching the panel closes no keyboard on the main screen.
     */
    void setActivityFocus(boolean focus) {
        activityFocus = focus;
        if (panel != null) {
            panel.takeFocus(!focus);
        }
        tellFocus();
    }

    /** Whether the panel has the focus. */
    boolean hasFocus() {
        return panel != null && panel.focus;
    }

    /** The app has the focus while one of its windows does, or it is between the two. */
    private void tellFocus() {
        handler.removeCallbacks(focusLost);
        if (!activityFocus && !hasFocus() && panel != null) {
            handler.postDelayed(focusLost, FOCUS_MOVES_MS);
        } else {
            activity.tellFocus(activityFocus || hasFocus());
        }
    }

    /** Looks for the screen again: it came or went, or the activity changed screens. */
    void look() {
        report();
        update();
    }

    /** The activity is going away. */
    void close() {
        manager.unregisterDisplayListener(this);
        open = false;
        update();
    }

    @Override
    public void onDisplayAdded(int id) {
        look();
    }

    @Override
    public void onDisplayRemoved(int id) {
        look();
    }

    @Override
    public void onDisplayChanged(int id) {
        look();
    }

    /**
     * Whether {@code activity} is on the device's other screen instead of the main one,
     * which cannot hold the second window.
     */
    static boolean misplaced(Activity activity) {
        Display own = activity.getWindowManager().getDefaultDisplay();
        return own.getDisplayId() != Display.DEFAULT_DISPLAY && second(activity, own);
    }

    /** The other built-in screen; null when the device has none. */
    private Display find() {
        int own = activity.getWindowManager().getDefaultDisplay().getDisplayId();
        for (Display display : manager.getDisplays(DisplayManager.DISPLAY_CATEGORY_PRESENTATION)) {
            if (display.getDisplayId() != own && second(activity, display)) {
                return display;
            }
        }
        return null;
    }

    /**
     * Whether {@code display} is a second screen of the device itself, not a monitor or
     * a cast: by Android's own list of them, or, before Android 16 has one, by its name,
     * which the system gives every built-in panel alike. A debuggable build takes any (an
     * emulator's simulated display), to work on this without the hardware.
     */
    private static boolean second(Context context, Display display) {
        DisplayManager manager = (DisplayManager) context.getSystemService(Context.DISPLAY_SERVICE);
        for (Display builtIn : manager.getDisplays(CATEGORY_BUILT_IN)) {
            if (builtIn.getDisplayId() == display.getDisplayId()) {
                return true;
            }
        }
        Display main = manager.getDisplay(Display.DEFAULT_DISPLAY);
        return (main != null && main.getName().equals(display.getName()))
                || (context.getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0;
    }

    /** Tells native code of the screen when it changed. */
    private void report() {
        Display display = find();
        float[] now = {0, 0, 0, 0};
        if (display != null) {
            DisplayMetrics metrics = new DisplayMetrics();
            display.getRealMetrics(metrics);
            now[0] = metrics.widthPixels;
            now[1] = metrics.heightPixels;
            now[2] = metrics.densityDpi;
            Display.Mode mode = display.getMode();
            for (Display.Mode other : display.getSupportedModes()) {
                if (other.getPhysicalWidth() == mode.getPhysicalWidth()
                        && other.getPhysicalHeight() == mode.getPhysicalHeight()) {
                    now[3] = Math.max(now[3], other.getRefreshRate());
                }
            }
        }
        if (!Arrays.equals(now, told)) {
            told = now;
            Log.i(TAG, display == null ? "no second screen"
                    : "second screen " + display.getDisplayId() + ": " + display.getName());
            StencilActivity.nativeSecondScreen((int) now[0], (int) now[1], (int) now[2], now[3]);
        }
    }

    /** Shows the panel where it belongs, or takes it away. */
    private void update() {
        Display display = open && visible ? find() : null;
        if (panel != null && (display == null
                || panel.getDisplay().getDisplayId() != display.getDisplayId())) {
            Panel old = panel;
            boolean had = old.focus;
            panel = null;
            old.dismiss();
            if (had) {
                tellFocus();
            }
        }
        if (panel == null && display != null) {
            Panel next = new Panel(display);
            next.setOnDismissListener(dialog -> {
                // The system closes a panel whose screen changed (its density, say).
                if (panel == next) {
                    panel = null;
                    tellFocus();
                    handler.postDelayed(this::update, SHOW_AGAIN_MS);
                }
            });
            try {
                next.show();
                panel = next;
            } catch (WindowManager.InvalidDisplayException e) {
                Log.w(TAG, "the second screen went away: " + e.getMessage());
            }
        }
    }

    /**
     * Native code's window: a surface filling the screen up to the system's bars. Those
     * stay: only a window with the focus may hide them, and this one rarely has it.
     */
    private final class Panel extends Presentation implements SurfaceHolder.Callback {
        // It has the focus.
        private boolean focus;

        Panel(Display display) {
            super(activity, display, android.R.style.Theme_DeviceDefault_NoActionBar);
        }

        @Override
        protected void onCreate(Bundle savedInstanceState) {
            super.onCreate(savedInstanceState);
            setCancelable(false);
            takeFocus(!activityFocus);
            Window window = getWindow();
            window.setBackgroundDrawable(new ColorDrawable(Color.BLACK));
            WindowManager.LayoutParams params = window.getAttributes();
            params.layoutInDisplayCutoutMode = Build.VERSION.SDK_INT >= 30
                    ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                    : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
            window.setAttributes(params);
            SurfaceView view = new TouchSurface(getContext());
            view.getHolder().addCallback(this);
            setContentView(view, new ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        }

        /** Has the panel take the focus where the system offers it, or never. */
        void takeFocus(boolean take) {
            int never = WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE;
            getWindow().setFlags(take ? 0 : never, never);
        }

        @Override
        public void onWindowFocusChanged(boolean hasFocus) {
            super.onWindowFocusChanged(hasFocus);
            focus = hasFocus;
            if (panel == this) {
                tellFocus();
            }
        }

        @Override
        public boolean dispatchKeyEvent(KeyEvent event) {
            int action = event.getAction();
            int code = event.getKeyCode();
            // The volume, say, is the system's; Back is the app's.
            if (action == KeyEvent.ACTION_MULTIPLE
                    || event.isSystem() && code != KeyEvent.KEYCODE_BACK) {
                return super.dispatchKeyEvent(event);
            }
            // The focus left with the key held: the window it went to hears it come up.
            if (event.isCanceled()) {
                return true;
            }
            int typed = event.getUnicodeChar();
            StencilActivity.nativeSecondKey(action == KeyEvent.ACTION_DOWN, code,
                    event.getSource(), event.getMetaState(),
                    (typed & KeyCharacterMap.COMBINING_ACCENT) != 0 ? 0 : typed,
                    event.getScanCode(), event.getRepeatCount() > 0);
            return true;
        }

        @Override
        public boolean dispatchGenericMotionEvent(MotionEvent event) {
            if (!event.isFromSource(InputDevice.SOURCE_JOYSTICK)) {
                return super.dispatchGenericMotionEvent(event);
            }
            float[] axes = new float[AXES.length];
            for (int i = 0; i < AXES.length; i++) {
                axes[i] = event.getAxisValue(AXES[i]);
            }
            StencilActivity.nativeSecondAxes(axes);
            return true;
        }

        @Override
        public void surfaceCreated(SurfaceHolder holder) {}

        @Override
        public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
            StencilActivity.nativeSecondSurface(holder.getSurface());
        }

        @Override
        public void surfaceDestroyed(SurfaceHolder holder) {
            StencilActivity.nativeSecondSurface(null);
        }
    }

    /** Hides {@code window}'s system bars until the user swipes for them. */
    @SuppressWarnings("deprecation")
    static void hideBars(Window window) {
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false);
            WindowInsetsController bars = window.getDecorView().getWindowInsetsController();
            if (bars != null) {
                bars.setSystemBarsBehavior(
                        WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                bars.hide(WindowInsets.Type.systemBars());
            }
        } else {
            window.getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                    | View.SYSTEM_UI_FLAG_FULLSCREEN | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_STABLE);
        }
    }

    /** The panel's surface, whose touches go to native code. */
    private static final class TouchSurface extends SurfaceView {
        TouchSurface(Context context) {
            super(context);
        }

        // A thumb holding a pad at the screen's edge must not start the Back gesture.
        @Override
        protected void onLayout(boolean changed, int left, int top, int right, int bottom) {
            super.onLayout(changed, left, top, right, bottom);
            if (changed && Build.VERSION.SDK_INT >= 29) {
                setSystemGestureExclusionRects(
                        Collections.singletonList(new Rect(0, 0, right - left, bottom - top)));
            }
        }

        @Override
        public boolean onTouchEvent(MotionEvent event) {
            if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                requestUnbufferedDispatch(event);
            }
            int count = event.getPointerCount();
            int[] ids = new int[count];
            int[] tools = new int[count];
            float[] at = new float[count * 3];
            for (int i = 0; i < count; i++) {
                ids[i] = event.getPointerId(i);
                tools[i] = event.getToolType(i);
                at[i * 3] = event.getX(i);
                at[i * 3 + 1] = event.getY(i);
                at[i * 3 + 2] = event.getPressure(i);
            }
            StencilActivity.nativeSecondTouch(event.getEventTime(), event.getActionMasked(),
                    event.getActionIndex(), ids, tools, at);
            return true;
        }
    }
}
