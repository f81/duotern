package so.stencil.platform;

import android.app.Activity;
import android.app.Dialog;
import android.content.res.TypedArray;
import android.graphics.Canvas;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;
import android.os.Build;
import android.os.Bundle;
import android.view.SurfaceHolder;
import android.view.Window;

/**
 * Stands in for the activity's window while a slow device starts the app. Android says
 * that an app isn't responding once a key press, or the stick of a controller that is
 * never quite still, has waited five seconds for a window of it, and the activity's own
 * shows with native code's first frame. This one looks like the launch screen, whose place
 * it takes, and drops what it gets. It draws without the graphics driver, which native code
 * is opening meanwhile: Android's own drawing would wait for that.
 */
final class LaunchWindow extends Dialog implements SurfaceHolder.Callback2 {
    // The size of the icon on Android's launch screen.
    private static final int ICON_DP = 160;

    private final Drawable background;
    private final Drawable icon;

    LaunchWindow(Activity activity) {
        super(activity, android.R.style.Theme_DeviceDefault_NoActionBar);
        TypedArray theme = getContext().obtainStyledAttributes(
                new int[] {android.R.attr.windowBackground});
        background = theme.getDrawable(0);
        theme.recycle();
        icon = getContext().getDrawable(activity.getApplicationInfo().icon);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setCancelable(false);
        Window window = getWindow();
        window.takeSurface(this);
        window.setWindowAnimations(0);
        // Behind the system's bars too, or the icon isn't in the screen's middle.
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false);
        }
    }

    @Override
    public void surfaceRedrawNeeded(SurfaceHolder holder) {
        Canvas canvas = holder.lockCanvas();
        if (canvas == null) {
            return;
        }
        Rect screen = holder.getSurfaceFrame();
        background.setBounds(screen);
        background.draw(canvas);
        int half = (int) (ICON_DP * getContext().getResources().getDisplayMetrics().density) / 2;
        icon.setBounds(screen.centerX() - half, screen.centerY() - half,
                screen.centerX() + half, screen.centerY() + half);
        icon.draw(canvas);
        holder.unlockCanvasAndPost(canvas);
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {}

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {}

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {}
}
