const event = await new Promise(resolve => {
  addEventListener('message', resolve, {once: true});
});
postMessage(event.data);
